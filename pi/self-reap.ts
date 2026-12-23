/**
 * self-reap.ts — runs INSIDE each agent (`pi --mode rpc` started by
 * pi-babysit), installed by that pi's own pi-babysit.
 *
 * An agent whose task is done becomes an idle RPC worker and, without this,
 * lingers until the absolute `--timeout` (default 15m) or an explicit
 * `babysit_kill`. That leaves dead-weight `pi` processes around for minutes.
 *
 * This reaper makes a finished subagent self-terminate after a short grace
 * window, WITHOUT breaking the two reasons it's normally kept alive:
 *
 *   1. Resume — `babysit_send` injects a follow-up task, which fires
 *      `before_agent_start` and CANCELS the pending reap. So a subagent you
 *      keep talking to never dies; only a genuinely-abandoned one does.
 *   2. Process parks — a turn that ends only to await a background-process
 *      exit notification (babysit_run inside the agent) also settles the agent, but pi resumes on its own. We
 *      detect a parked toolResult anywhere in that run (same rule the starter
 *      uses) and DON'T schedule a reap, so a subagent waiting on a long
 *      build/test is never false-killed.
 *
 * The exit runs the quit cleanup first (`beforeExit`, bounded by
 * BEFORE_EXIT_BOUND_MS): process.exit emits no `session_shutdown`, so the
 * processes the agent started without a timeout would otherwise outlive it.
 *
 * Only an agent with a parent is reaped: the reaper is the cleanup for an
 * agent its starter may forget, and a top-level agent is one a person talks to
 * directly. The parent is read from babysit when the grace expires (`hasParent`),
 * not at launch, because `babysit parent` adds, moves or clears it at any time.
 * Without a parent, or when the lookup fails, the agent stays and the grace
 * starts again, so a parent added later is noticed within two graces.
 *
 * Grace window: $PI_BABYSIT_REAP_AFTER, which the starter sets from
 * babysit_run's `reapAfter` (e.g. "30s", "2m"; default 120s). "off"/"none"/"0"
 * (or any zero duration) disables it (falls back to the absolute --timeout).
 *
 * index.ts imports this module and installs the reaper in every RPC pi that
 * runs under babysit (agents started by babysit_run, by babysit-app or by
 * hand), next to self-limits.ts (an agent's own budget and time warning, for
 * PI_BABYSIT_SUBAGENT=1 only). It is also the dependency-free leaf they all
 * share, so the duration grammar and formatting live here.
 */
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

const DURATION_UNIT_MS = { ms: 1, s: 1_000, m: 60_000, h: 3_600_000, d: 86_400_000 } as const;
export type DurationUnit = keyof typeof DURATION_UNIT_MS;

/**
 * A duration in babysit's grammar: `500ms`, `30s`, `10m`, `2h`, `1d`, or a bare
 * number of seconds; case-insensitive, with optional whitespace around the
 * number and unit. The one parser pi-babysit uses for validation, metadata and
 * the values it hands to babysit, so a value accepted in one place means the
 * same everywhere. Zero is returned as 0; callers decide what zero means.
 * Null when the value is not a duration or does not fit a safe integer.
 */
export function parseDuration(value: string | undefined): { amount: number; unit: DurationUnit; ms: number } | null {
	if (value === undefined) return null;
	const match = /^(\d+)\s*(ms|s|m|h|d)?$/i.exec(value.trim());
	if (!match) return null;
	const amount = Number(match[1]);
	const unit = (match[2]?.toLowerCase() ?? "s") as DurationUnit;
	const ms = amount * DURATION_UNIT_MS[unit];
	return Number.isSafeInteger(ms) ? { amount, unit, ms } : null;
}

/** Compact duration formatting: "42s", "3m12s", "1h04m". */
export function fmtDuration(ms: number): string {
	const s = Math.max(0, Math.round(ms / 1000));
	if (s < 60) return `${s}s`;
	const m = Math.floor(s / 60);
	if (m < 60) return `${m}m${String(s % 60).padStart(2, "0")}s`;
	const h = Math.floor(m / 60);
	return `${h}h${String(m % 60).padStart(2, "0")}m`;
}

/** `parseDuration` in milliseconds. */
export function parseDurationMs(value: string | undefined): number | null {
	return parseDuration(value)?.ms ?? null;
}

/**
 * The idle-reap grace in milliseconds, or null when reaping is disabled:
 * `off`, `none`, any zero duration (`0`, `0s`, …), or a value that is not a
 * duration.
 */
export function reapGraceMs(value: string | undefined): number | null {
	const ms = parseDurationMs(value);
	return ms === null || ms === 0 ? null : ms;
}

/**
 * Upper bound for the cleanup an agent runs before it exits on its own (idle
 * reap, budget): the quit cleanup terminates the processes it started without
 * a timeout. The exit happens after this bound even if the cleanup hangs. It
 * leaves room for a registry sync that times out (10s) plus a kill
 * confirmation (4s), so one slow host does not use it up.
 */
export const BEFORE_EXIT_BOUND_MS = 20_000;

/** Cleanup run before an agent exits on its own; bounded by BEFORE_EXIT_BOUND_MS. */
export type BeforeExit = () => Promise<void>;

/** Why a tool call is blocked once a self-exit has begun. */
export const EXITING_REFUSAL = "This agent is stopping itself and takes no new work.";

/**
 * Once `exiting()` is true, refuse new work: a prompt or steering message is
 * handled without a run (its sender sees the `handled` disposition), and a
 * tool call is blocked, so nothing is started that the exit would drop or
 * orphan. A run that already started before the exit began keeps going until
 * the exit.
 */
export function refuseWorkWhileExiting(pi: Pick<ExtensionAPI, "on">, exiting: () => boolean): void {
	pi.on("input", () => (exiting() ? { action: "handled" as const } : undefined));
	pi.on("tool_call", () => (exiting() ? { block: true, reason: EXITING_REFUSAL } : undefined));
}

/**
 * Run `beforeExit` (bounded by `boundMs`; errors are ignored), then `exit`.
 * Self-exits use `process.exit`, which emits no `session_shutdown`, so they
 * run the quit cleanup through this instead.
 */
export async function exitAfterCleanup(
	code: number,
	beforeExit: BeforeExit | undefined,
	exit: (code: number) => void,
	boundMs = BEFORE_EXIT_BOUND_MS,
): Promise<void> {
	if (beforeExit) {
		let timer: ReturnType<typeof setTimeout> | undefined;
		await Promise.race([
			Promise.resolve()
				.then(beforeExit)
				.catch(() => undefined),
			new Promise<void>((resolve) => {
				timer = setTimeout(resolve, boundMs);
			}),
		]);
		clearTimeout(timer);
	}
	exit(code);
}

// The parked-turn rule, shared with index.ts (the starter's completion check)
// and self-limits.ts. A turn that ends after `babysit_run { command }` can be
// parked awaiting an automatic process-exit notification. A later terminal
// babysit_wait/kill for that same id consumes the start, however, so it must
// not make a completed task look parked. (A subagent-profile run does not
// carry the marker.) Scan the whole run, because models sometimes add an
// assistant note after the marker-bearing tool result; walk backwards so only
// a terminal collection after a start consumes it, and count, so repeated
// starts that reuse an id are kept.
export type ParkedMessage = {
	role?: string;
	toolName?: string;
	content?: unknown;
	details?: {
		id?: string;
		kind?: string;
		status?: string | { id?: string; state?: string };
		results?: Array<{ id?: string; kind?: string }>;
		first?: { id?: string; kind?: string };
		alsoFinished?: Array<{ id?: string; kind?: string }>;
	};
};

export function isParked(messages: ParkedMessage[] | undefined): boolean {
	if (!messages) return false;
	const terminalCounts = new Map<string, number>();
	const addTerminal = (id: string) => terminalCounts.set(id, (terminalCounts.get(id) ?? 0) + 1);

	for (let index = messages.length - 1; index >= 0; index--) {
		const message = messages[index];
		if (message?.role !== "toolResult") continue;
		if (message.toolName === "babysit_wait") {
			const status = message.details?.status;
			if (
				status &&
				typeof status === "object" &&
				typeof status.id === "string" &&
				typeof status.state === "string" &&
				status.state !== "running"
			) {
				addTerminal(status.id);
			}
			for (const result of [...(message.details?.results ?? []), ...(message.details?.alsoFinished ?? [])]) {
				if (result.kind === "exited" && typeof result.id === "string") addTerminal(result.id);
			}
			const first = message.details?.first;
			if (first?.kind === "exited" && typeof first.id === "string") addTerminal(first.id);
			continue;
		}
		if (
			message.toolName === "babysit_kill" &&
			typeof message.details?.id === "string" &&
			["exited", "killed", "dead"].includes(String(message.details.status))
		) {
			addTerminal(message.details.id);
			continue;
		}
		if (message.toolName !== "babysit_run") continue;
		const text = Array.isArray(message.content)
			? message.content
					.filter((part): part is { type: "text"; text: string } =>
						Boolean(part && typeof part === "object" && part.type === "text" && typeof part.text === "string"),
					)
					.map((part) => part.text)
					.join("")
			: typeof message.content === "string"
				? message.content
				: "";
		const textMatch = /^Process started \(id: ([^)]+)\)\. \[notify-on-exit\]\nLog: /.exec(text);
		const structuredStart =
			message.details?.kind === "process" && message.details.status === "started";
		if (!structuredStart && !textMatch) continue;
		const id = typeof message.details?.id === "string" ? message.details.id : textMatch?.[1];
		if (!id) return true;
		const count = terminalCounts.get(id) ?? 0;
		if (count === 0) return true;
		if (count === 1) terminalCounts.delete(id);
		else terminalCounts.set(id, count - 1);
	}
	return false;
}

export interface SelfReaperDeps {
	/** Idle grace in ms (null = disabled); defaults to $PI_BABYSIT_REAP_AFTER or 120s. */
	graceMs?: number | null;
	/** Cleanup before the reap exit (the quit cleanup), bounded by `beforeExitBoundMs`. */
	beforeExit?: BeforeExit;
	beforeExitBoundMs?: number;
	exit?: (code: number) => void;
	/**
	 * Whether babysit currently records a parent for this agent: true, false,
	 * or undefined when unknown (the lookup failed). Asked when the grace
	 * expires; only true lets the reap go ahead. Omitted: always true.
	 */
	hasParent?: () => Promise<boolean | undefined>;
}

export default function installSelfReaper(pi: Pick<ExtensionAPI, "on">, deps: SelfReaperDeps = {}): boolean {
	const graceMs = deps.graceMs !== undefined ? deps.graceMs : reapGraceMs(process.env.PI_BABYSIT_REAP_AFTER ?? "120s");
	if (graceMs == null) return false; // reaping disabled
	const exit = deps.exit ?? ((code: number) => process.exit(code));

	let timer: ReturnType<typeof setTimeout> | undefined;
	let lastEndWasParked = false;
	/** Settled (not parked) and no run started since: the reap is due after the grace. */
	let idle = false;
	let compacting = false;
	let exiting = false;
	/** Bumped by every cancel, so a parent lookup that outlived its grace is dropped. */
	let generation = 0;
	const cancel = () => {
		generation++;
		if (timer) {
			clearTimeout(timer);
			timer = undefined;
		}
	};
	const due = async (armed: number) => {
		let parent: boolean | undefined = true;
		if (deps.hasParent) {
			try {
				parent = await deps.hasParent();
			} catch {
				parent = undefined;
			}
		}
		// Work, a compaction or another grace started while babysit answered.
		if (armed !== generation || !idle || compacting || exiting) return;
		if (parent !== true) {
			// Top-level (or unknown): stay, and look again after another grace.
			arm();
			return;
		}
		// In RPC mode ctx.shutdown() only sets a flag that is checked on the next
		// command or agent_settled event. An already-idle worker receives neither,
		// so it would remain alive indefinitely. At this point the grace elapsed,
		// the agent is settled, parked turns were excluded, and it has a parent;
		// exit cleanly after the quit cleanup (process.exit emits no
		// session_shutdown).
		exiting = true;
		void exitAfterCleanup(0, deps.beforeExit, exit, deps.beforeExitBoundMs);
	};
	const arm = () => {
		cancel();
		if (!idle || compacting || exiting) return;
		const armed = generation;
		timer = setTimeout(() => {
			timer = undefined;
			void due(armed);
		}, graceMs);
		timer.unref?.();
	};

	// A new task/turn is starting — the subagent is wanted again. Stand down.
	pi.on("before_agent_start", () => {
		cancel();
		idle = false;
		lastEndWasParked = false;
	});

	// A compaction (compact_context aborts the run first, then compacts and
	// continues) is work: no reap while it runs. After it, an agent still idle
	// gets a fresh grace.
	pi.on("session_before_compact", () => {
		compacting = true;
		cancel();
	});
	const compactionOver = () => {
		compacting = false;
		arm();
	};
	pi.on("session_compact", compactionOver);
	pi.on("session_compact_failed", compactionOver);

	pi.on("agent_end", (event) => {
		const messages = (event as { messages?: ParkedMessage[] }).messages;
		lastEndWasParked = isParked(messages);
	});

	// Once the exit has begun (its cleanup may take seconds), a new message
	// would be accepted and then dropped. A prompt whose input handling passed
	// just before the timer fired can still start a run; the exit ends it.
	refuseWorkWhileExiting(pi, () => exiting);

	// agent_end can precede automatic retries, compaction retries, and queued
	// continuations. Start the grace timer only once Pi is truly settled. An
	// aborted run that nothing resumes (an Esc left alone) is reaped like a
	// finished one; its starter reports that the agent exited mid-task.
	pi.on("agent_settled", () => {
		idle = !lastEndWasParked;
		arm();
	});
	return true;
}
