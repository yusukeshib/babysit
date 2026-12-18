/**
 * Session state shared by the processes of one Claude Code process: its MCP
 * server (the babysit tools and the poller) and its hook handlers.
 *
 * Key: the Claude Code process, as `<pid>-<start time>`. The MCP server is a
 * direct child of Claude Code (its parent pid) and hooks get `$CLAUDE_PID`
 * (or run as its children), so both derive the same key without a handshake.
 * The start time keeps a reused pid from inheriting a dead process's state.
 * A key whose process is gone is stale and removed by the next MCP server.
 *
 * Files in a state directory:
 *   activity          "busy" or "idle": whether Claude is running a turn.
 *   session.json      the Claude session (id, model, transcript), from SessionStart.
 *   mcp.pid           the MCP server's pid.
 *   sessions/<id>.json  the babysit sessions this Claude started or addressed (Meta).
 *   notify/*.json     pending notifications (process exits, settled agents),
 *                     written by the MCP server, claimed once by rename.
 *   claims/           one-time claims (a settle collected or notified once).
 *   waiter            pid of the one hook process that waits to wake Claude.
 *   usage.jsonl       usage charged to this session for agents it started.
 *   limits.json       an agent's own task counters (agent side, hooks).
 *   exiting           present once an agent is stopping itself.
 *   reaper            pid of an agent's armed idle-reap timer process.
 *   shutdown-request  babysit_kill { id: "self" }: stop after the reply.
 *   quit-done         SessionEnd ran the quit cleanup.
 */
import { execFileSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";

export const STATE_ROOT_ENV = "BABYSIT_CLAUDE_STATE_DIR";

export function stateRoot(): string {
	return process.env[STATE_ROOT_ENV] || path.join(os.homedir(), ".babysit", "claude-state");
}

/** Start time of `pid` (epoch seconds), or undefined when it is not running. */
export function processStartTime(pid: number): number | undefined {
	if (!Number.isInteger(pid) || pid <= 1) return undefined;
	try {
		const out = execFileSync("ps", ["-o", "lstart=", "-p", String(pid)], { encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] }).trim();
		const ms = Date.parse(out);
		return Number.isFinite(ms) ? Math.floor(ms / 1000) : undefined;
	} catch {
		return undefined;
	}
}

export function stateKey(pid: number): string | undefined {
	const start = processStartTime(pid);
	return start === undefined ? undefined : `${pid}-${start}`;
}

export function stateDirFor(pid: number): string | undefined {
	const key = stateKey(pid);
	if (!key) return undefined;
	const dir = path.join(stateRoot(), "state", key);
	fs.mkdirSync(path.join(dir, "notify"), { recursive: true });
	fs.mkdirSync(path.join(dir, "sessions"), { recursive: true });
	fs.mkdirSync(path.join(dir, "claims"), { recursive: true });
	return dir;
}

export function isAlive(pid: number): boolean {
	try {
		process.kill(pid, 0);
		return true;
	} catch (error) {
		return (error as NodeJS.ErrnoException).code === "EPERM";
	}
}

/** Remove state directories of Claude processes that are gone. */
export function removeStaleStates(): void {
	const dir = path.join(stateRoot(), "state");
	let names: string[];
	try {
		names = fs.readdirSync(dir);
	} catch {
		return;
	}
	for (const name of names) {
		const match = /^(\d+)-(\d+)$/.exec(name);
		if (!match) continue;
		const pid = Number(match[1]);
		if (isAlive(pid) && stateKey(pid) === name) continue;
		fs.rmSync(path.join(dir, name), { recursive: true, force: true });
	}
}

export function writeAtomic(file: string, content: string): void {
	const temp = `${file}.${process.pid}.${randomUUID()}.tmp`;
	fs.writeFileSync(temp, content);
	fs.renameSync(temp, file);
}

export function readText(file: string): string | undefined {
	try {
		return fs.readFileSync(file, "utf8");
	} catch {
		return undefined;
	}
}

export function readJson<T>(file: string): T | undefined {
	const text = readText(file);
	if (text === undefined) return undefined;
	try {
		return JSON.parse(text) as T;
	} catch {
		return undefined;
	}
}

/** Claim `key` once across processes; true for the one claimant. */
export function claimOnce(dir: string, key: string): boolean {
	const file = path.join(dir, "claims", key.replace(/[^A-Za-z0-9_.-]/g, "_"));
	try {
		fs.closeSync(fs.openSync(file, "wx"));
		return true;
	} catch {
		return false;
	}
}

export function isClaimed(dir: string, key: string): boolean {
	return fs.existsSync(path.join(dir, "claims", key.replace(/[^A-Za-z0-9_.-]/g, "_")));
}

export type Activity = "busy" | "idle";

export function readActivity(dir: string): Activity | undefined {
	const text = readText(path.join(dir, "activity"))?.trim();
	return text === "busy" || text === "idle" ? text : undefined;
}

export function writeActivity(dir: string, activity: Activity): void {
	writeAtomic(path.join(dir, "activity"), activity);
}

export interface Notification {
	kind?: "process" | "subagent";
	content: string;
	createdAt: number;
}

export function queueNotification(dir: string, notification: Notification): void {
	const name = `${String(notification.createdAt).padStart(15, "0")}-${randomUUID()}.json`;
	writeAtomic(path.join(dir, "notify", name), JSON.stringify(notification));
}

/** Pending notification files, oldest first. */
export function pendingNotifications(dir: string): string[] {
	try {
		return fs
			.readdirSync(path.join(dir, "notify"))
			.filter((name) => name.endsWith(".json"))
			.sort();
	} catch {
		return [];
	}
}

/**
 * Claim every pending notification (each exactly once across processes: the
 * rename succeeds for one claimant only) and return them, oldest first.
 */
export function claimNotifications(dir: string): Notification[] {
	const claimed: Notification[] = [];
	for (const name of pendingNotifications(dir)) {
		const from = path.join(dir, "notify", name);
		const to = `${from}.claimed-${process.pid}`;
		try {
			fs.renameSync(from, to);
		} catch {
			continue;
		}
		const notification = readJson<Notification>(to);
		fs.rmSync(to, { force: true });
		if (notification && typeof notification.content === "string") claimed.push(notification);
	}
	return claimed;
}

/** The text that wakes Claude for `notifications` (self-explanatory: hooks show it as a hook error). */
export function notificationText(notifications: Notification[]): string {
	return [
		"babysit notification (not an error; it reports work you started with the babysit tools):",
		...notifications.map((notification) => notification.content.trim()),
	].join("\n\n");
}

// ---------------------------------------------------------------------------
// tracked sessions
// ---------------------------------------------------------------------------

export interface SubagentBudget {
	maxCost?: number;
	maxTurns?: number;
	maxToolCalls?: number;
	maxUsageTokens?: number;
}

export interface UsageTotals {
	input: number;
	output: number;
	cacheRead: number;
	cacheWrite: number;
	cost: number;
}

export const zeroUsage = (): UsageTotals => ({ input: 0, output: 0, cacheRead: 0, cacheWrite: 0, cost: 0 });

/** A babysit session this Claude started (or addressed: a reference). */
export interface Meta {
	/** The id the model uses (the name, or a generated one). */
	id: string;
	/** The session's id in its host's babysit registry. */
	babysitId: string;
	host?: string;
	kind: "process" | "subagent";
	/** Not started here: addressed by its babysit id. */
	reference?: boolean;
	description?: string;
	command?: string;
	task?: string;
	model?: string;
	startedAt: number;
	timeoutMs?: number;
	deadlineAt?: number;
	reapAfter?: string;
	budget?: SubagentBudget;
	notificationGroup?: string;
	/** Process: its exit was reported (notification, wait or kill). */
	notified?: boolean;
	/** Process: a foreground wait reports its exit (the poller holds back). */
	waitingInline?: boolean;
	/** Process: never notify (killed here). */
	suppressed?: boolean;
	/** Agent: start of the window of the answer owed to this session (log offset). */
	promptOffset?: number;
	/** Agent: an answer is owed (a task or message sent from here, not yet collected). */
	owed?: boolean;
	/** Agent: cumulative usage already charged to this session. */
	charged?: UsageTotals;
	/** Terminal state once observed. */
	finalState?: string;
	finalExitCode?: number | null;
}

export function metaFile(dir: string, id: string): string {
	return path.join(dir, "sessions", `${id}.json`);
}

export function readMeta(dir: string, id: string): Meta | undefined {
	return readJson<Meta>(metaFile(dir, id));
}

export function writeMeta(dir: string, meta: Meta): void {
	writeAtomic(metaFile(dir, meta.id), JSON.stringify(meta));
}

export function updateMeta(dir: string, id: string, update: (meta: Meta) => Meta | undefined): Meta | undefined {
	const meta = readMeta(dir, id);
	if (!meta) return undefined;
	const next = update(meta);
	if (next) writeMeta(dir, next);
	return next;
}

export function allMeta(dir: string): Meta[] {
	let names: string[];
	try {
		names = fs.readdirSync(path.join(dir, "sessions"));
	} catch {
		return [];
	}
	return names
		.filter((name) => name.endsWith(".json"))
		.map((name) => readMeta(dir, name.slice(0, -5)))
		.filter((meta): meta is Meta => meta !== undefined)
		.sort((a, b) => a.startedAt - b.startedAt);
}

// ---------------------------------------------------------------------------
// usage ledger
// ---------------------------------------------------------------------------

/** Usage charged to a session for one agent's settled work. */
export interface UsageLedgerEntry extends UsageTotals {
	id?: string;
	note?: string;
	at?: number;
}

export function appendUsage(dir: string, entry: UsageLedgerEntry): void {
	fs.appendFileSync(path.join(dir, "usage.jsonl"), `${JSON.stringify(entry)}\n`);
}

export function usageTotals(dir: string | undefined): UsageTotals {
	const totals = zeroUsage();
	if (!dir) return totals;
	for (const line of (readText(path.join(dir, "usage.jsonl")) ?? "").split("\n")) {
		if (!line.trim()) continue;
		try {
			const entry = JSON.parse(line) as Partial<UsageTotals>;
			for (const key of ["input", "output", "cacheRead", "cacheWrite", "cost"] as const) {
				const value = entry[key];
				if (typeof value === "number" && Number.isFinite(value) && value > 0) totals[key] += value;
			}
		} catch {
			/* a torn line is skipped */
		}
	}
	return totals;
}

export function usageTokens(totals: UsageTotals): number {
	return totals.input + totals.output + totals.cacheRead + totals.cacheWrite;
}

export function formatUsage(totals: UsageTotals): string {
	return `$${totals.cost.toFixed(4)} (${usageTokens(totals)} tokens)`;
}
