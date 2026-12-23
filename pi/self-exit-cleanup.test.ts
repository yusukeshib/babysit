import { expect, test } from "bun:test";
import { argsSelectRpcMode, isPiRpcCommand, KILL_CONFIRM_TIMEOUT_MS, sessionHasParent } from "./index.ts";
import { SYNC_TIMEOUT_MS } from "./registry-channel.ts";
import installSelfReaper, { BEFORE_EXIT_BOUND_MS, EXITING_REFUSAL, exitAfterCleanup } from "./self-reap.ts";
import { installSelfLimits } from "./self-limits.ts";
import { runFakeScenario } from "./test-support/fake-babysit.ts";

/** Resolve once `done()` holds, polling; fail after `ms`. */
async function until(done: () => boolean, ms = 5_000): Promise<void> {
	for (const end = Date.now() + ms; !done(); ) {
		if (Date.now() > end) throw new Error("condition not reached in time");
		await new Promise((resolve) => setTimeout(resolve, 5));
	}
}

type Handler = (event: unknown) => unknown;
function hookRecorder() {
	const hooks = new Map<string, Handler[]>();
	const pi = { on: (name: string, handler: Handler) => hooks.set(name, [...(hooks.get(name) ?? []), handler]), sendMessage() {} };
	const emit = (name: string, event: Record<string, unknown> = {}) =>
		(hooks.get(name) ?? []).map((handler) => handler({ type: name, ...event }));
	return { pi, emit };
}

test("the idle reap is installed only for an RPC pi, and reads the parent from status --json", async () => {
	expect(argsSelectRpcMode(["--mode", "rpc", "--model", "m"])).toBe(true);
	expect(argsSelectRpcMode(["--mode=rpc"])).toBe(true);
	expect(argsSelectRpcMode([])).toBe(false);
	expect(argsSelectRpcMode(["--mode", "json"])).toBe(false);
	expect(argsSelectRpcMode(["--model", "rpc"])).toBe(false);
	expect(isPiRpcCommand(["/bin/pi", "--mode", "rpc"])).toBe(true);
	expect(isPiRpcCommand(["node", "--mode", "rpc"])).toBe(false);

	const asks: string[][] = [];
	const answer = (stdout: string, code = 0) => async (args: string[]) => {
		asks.push(args);
		return { stdout, code };
	};
	expect(await sessionHasParent("me", answer(JSON.stringify({ session: "me", status: { parent: "lead" } })))).toBe(true);
	expect(asks[0]).toEqual(["status", "-s", "me", "--json"]);
	expect(await sessionHasParent("me", answer(JSON.stringify({ status: { parent: null } })))).toBe(false);
	// An older babysit without the field, a failure, or garbage: unknown.
	expect(await sessionHasParent("me", answer(JSON.stringify({ status: { state: "running" } })))).toBeUndefined();
	expect(await sessionHasParent("me", answer("", 1))).toBeUndefined();
	expect(await sessionHasParent("me", answer("not json"))).toBeUndefined();
});

test("the self-exit bound leaves room for a registry sync that times out and a kill confirmation", () => {
	expect(BEFORE_EXIT_BOUND_MS).toBeGreaterThan(SYNC_TIMEOUT_MS + KILL_CONFIRM_TIMEOUT_MS);
});

test("a self-exit runs its cleanup first, and exits after the bound if the cleanup hangs or fails", async () => {
	const order: string[] = [];
	await exitAfterCleanup(3, async () => {
		order.push("cleanup");
	}, (code) => order.push(`exit ${code}`));
	expect(order).toEqual(["cleanup", "exit 3"]);

	const exits: number[] = [];
	const started = Date.now();
	await exitAfterCleanup(0, () => new Promise<void>(() => {}), (code) => exits.push(code), 30);
	expect(exits).toEqual([0]);
	expect(Date.now() - started).toBeGreaterThanOrEqual(25);
	await exitAfterCleanup(0, async () => {
		throw new Error("registry unreachable");
	}, (code) => exits.push(code));
	expect(exits).toEqual([0, 0]);
});

test("the idle reaper runs the cleanup before its exit, and never reaps a parked run", async () => {
	const { pi, emit } = hookRecorder();
	const order: string[] = [];
	const installed = installSelfReaper(
		pi as never,
		{ graceMs: 10, beforeExit: async () => void order.push("cleanup"), exit: (code) => order.push(`exit ${code}`) },
	);
	expect(installed).toBe(true);
	const parked = [{
		role: "toolResult",
		toolName: "babysit_run",
		content: [{ type: "text", text: "Process started (id: build). [notify-on-exit]\nLog: x" }],
		details: { id: "build", kind: "process", status: "started" },
	}];
	emit("agent_end", { messages: parked });
	emit("agent_settled");
	// A parked run is not reaped: well past the grace, nothing happened.
	await new Promise((resolve) => setTimeout(resolve, 40));
	expect(order).toEqual([]);
	emit("before_agent_start");
	emit("agent_end", { messages: [] });
	emit("agent_settled");
	await until(() => order.length === 2);
	expect(order).toEqual(["cleanup", "exit 0"]);
	expect(installSelfReaper({ on() {} } as never, { graceMs: null })).toBe(false);
});

test("the idle reaper reaps only while the agent has a parent, read when the grace is up", async () => {
	const { pi, emit } = hookRecorder();
	const exits: number[] = [];
	let parent: boolean | undefined | "throw" = false;
	let lookups = 0;
	installSelfReaper(pi as never, {
		graceMs: 10,
		exit: (code) => exits.push(code),
		hasParent: async () => {
			lookups++;
			if (parent === "throw") throw new Error("babysit unreachable");
			return parent;
		},
	});
	emit("agent_end", { messages: [] });
	emit("agent_settled");
	// Top-level: it stays, and looks again after every grace.
	await until(() => lookups >= 3);
	expect(exits).toEqual([]);
	// Unknown (no answer, or a failed lookup): it stays too.
	parent = undefined;
	const unknownFrom = lookups;
	await until(() => lookups >= unknownFrom + 2);
	parent = "throw";
	const failedFrom = lookups;
	await until(() => lookups >= failedFrom + 2);
	expect(exits).toEqual([]);
	// A parent added later (`babysit parent`) is noticed at the next grace.
	parent = true;
	await until(() => exits.length === 1);
	expect(exits).toEqual([0]);
});

test("work that starts while the parent lookup runs cancels the reap", async () => {
	const { pi, emit } = hookRecorder();
	const exits: number[] = [];
	let answer: ((value: boolean) => void) | undefined;
	installSelfReaper(pi as never, {
		graceMs: 10,
		exit: (code) => exits.push(code),
		hasParent: () => new Promise<boolean>((resolve) => {
			answer = resolve;
		}),
	});
	emit("agent_end", { messages: [] });
	emit("agent_settled");
	await until(() => answer !== undefined);
	emit("before_agent_start");
	answer?.(true);
	await new Promise((resolve) => setTimeout(resolve, 40));
	expect(exits).toEqual([]);
});

test("once a self-exit has begun, the agent refuses new messages and tool calls", async () => {
	// Reap: the cleanup hangs, so the agent stays in its exit.
	const reaper = hookRecorder();
	let cleanupStarted = false;
	installSelfReaper(reaper.pi as never, {
		graceMs: 10,
		beforeExit: () => {
			cleanupStarted = true;
			return new Promise<void>(() => {});
		},
		beforeExitBoundMs: 60_000,
		exit() {},
	});
	expect(reaper.emit("input", { text: "Work", source: "rpc" })).toEqual([undefined]);
	expect(reaper.emit("tool_call", { toolName: "babysit_run" })).toEqual([undefined]);
	reaper.emit("agent_end", { messages: [] });
	reaper.emit("agent_settled");
	await until(() => cleanupStarted);
	expect(reaper.emit("input", { text: "Work", source: "rpc" })).toEqual([{ action: "handled" }]);
	expect(reaper.emit("tool_call", { toolName: "babysit_run" })).toEqual([{ block: true, reason: EXITING_REFUSAL }]);

	// Budget: the over-budget run starts no tool once the exit began.
	const limits = hookRecorder();
	const timers: Array<() => void> = [];
	installSelfLimits(limits.pi as never, { budget: { maxTurns: 1 } }, {
		setTimer: (fn) => timers.push(fn),
		clearTimer() {},
		beforeExit: () => new Promise<void>(() => {}),
		exit() {},
	});
	limits.emit("before_agent_start", { messageType: "user", prompt: "Work" });
	limits.emit("turn_start");
	expect(limits.emit("tool_call", { toolName: "bash" })).toEqual([undefined]);
	// The hard grace expires.
	timers.shift()?.();
	expect(limits.emit("tool_call", { toolName: "bash" })).toEqual([{ block: true, reason: EXITING_REFUSAL }]);
	expect(limits.emit("input", { text: "More", source: "rpc" })).toEqual([{ action: "handled" }]);
});

test("a message an exiting agent refused is reported, not taken as a new task", () => {
	const ev = (event: unknown) => `${JSON.stringify(event)}\n`;
	const settled = ev({ type: "agent_start" }) + ev({ type: "agent_end", messages: [] }) + ev({ type: "agent_settled" });
	const agent = { id: "agent-1", state: "running", alive: true, parent: "pi-test", cmd: ["pi", "--mode", "rpc"] };
	const result = runFakeScenario(`
await startSession();
writeMeta('agent', { kind: 'subagent', parent: 'pi-test', babysitId: 'agent-1', promptOffset: 0, subagentCollectedOffset: 0, startedAt: Date.now(), reapAfter: '120s' });
const sent = await call('send', { id: 'agent', text: 'Another task', mode: 'task' });
assert(sent.isError, text(sent));
assert.match(text(sent), /handled the message without taking it as a task/);
assert.equal(meta('agent').promptOffset, 0, 'a refused message opened a new task window');
`, { sessions: { local: { "agent-1": agent } }, logs: { "agent-1": settled }, disposition: "handled" });
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});

/** A registry where this pi's own session (FAKE_PI_SESSION) has a parent, so its idle reap may go ahead. */
const withParent = { sessions: { local: { "pi-test": { id: "pi-test", state: "running", alive: true, parent: "lead", cmd: ["pi", "--mode", "rpc"] } } } };

/**
 * An agent's own pi (PI_BABYSIT_SUBAGENT=1) started a process without a
 * timeout, then exits on its own: the process is killed before the exit.
 * process.exit is replaced to observe the exit; `trigger` drives the second
 * extension instance's hooks (all handlers, in order).
 */
function selfExitScenario(trigger: string, env: Record<string, string>, state: Record<string, unknown> = {}) {
	return runFakeScenario(
		`
await startSession();
const exits = [];
const realExit = process.exit;
process.exit = (code) => { exits.push({ code, calls: read().calls.length }); };
const started = await call('run', { name: 'dev', command: 'serve', timeout: 'none', continueAfterStart: true });
assert(!started.isError, text(started));
const all = new Map();
extension({ registerTool() {}, on: (n, h) => all.set(n, [...(all.get(n) ?? []), h]), getActiveTools: () => [], getThinkingLevel: () => 'low', sendMessage() {}, appendUsage() {} });
const emit = async (name, event = {}) => { for (const handler of all.get(name) ?? []) await handler({ type: name, ...event }, ctx); };
${trigger}
for (const end = Date.now() + 10_000; exits.length === 0 && Date.now() < end; ) await new Promise((resolve) => setTimeout(resolve, 20));
process.exit = realExit;
assert.equal(exits.length, 1, 'no self-exit');
const calls = read().calls;
const kill = calls.findIndex((c) => c.args[0] === 'kill' && c.args.includes(meta('dev').babysitId));
assert(kill >= 0, 'the process was not killed: ' + JSON.stringify(calls.map((c) => c.args.join(' '))));
assert(kill < exits[0].calls, 'killed only after the exit');
assert.equal(read().sessions.local[meta('dev').babysitId].state, 'killed');
`,
		state,
		{ env: { PI_BABYSIT_SUBAGENT: "1", ...env } },
	);
}

test("an agent's idle reap terminates the processes it started without a timeout", () => {
	const result = selfExitScenario(
		"await emit('agent_end', { messages: [] }); await emit('agent_settled');",
		{ PI_BABYSIT_REAP_AFTER: "100ms" },
		withParent,
	);
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});

test("an agent without a parent is not idle-reaped, and reads its parent from babysit status", () => {
	const result = runFakeScenario(
		`
await startSession();
const exits = [];
const realExit = process.exit;
process.exit = (code) => { exits.push(code); };
const all = new Map();
extension({ registerTool() {}, on: (n, h) => all.set(n, [...(all.get(n) ?? []), h]), getActiveTools: () => [], getThinkingLevel: () => 'low', sendMessage() {}, appendUsage() {} });
const emit = async (name, event = {}) => { for (const handler of all.get(name) ?? []) await handler({ type: name, ...event }, ctx); };
await emit('agent_end', { messages: [] });
await emit('agent_settled');
const lookups = () => read().calls.filter((c) => c.args[0] === 'status' && c.args.includes('pi-test')).length;
for (const end = Date.now() + 5_000; lookups() < 2 && Date.now() < end; ) await new Promise((resolve) => setTimeout(resolve, 20));
assert(lookups() >= 2, 'the parent was not looked up again after the grace');
assert.deepEqual(exits, [], 'a top-level agent reaped itself');
// A parent added later is noticed.
const state = read();
state.sessions.local['pi-test'].parent = 'lead';
set({ sessions: state.sessions });
for (const end = Date.now() + 5_000; exits.length === 0 && Date.now() < end; ) await new Promise((resolve) => setTimeout(resolve, 20));
process.exit = realExit;
assert.deepEqual(exits, [0], 'the agent did not reap itself once it had a parent');
`,
		{ sessions: { local: { "pi-test": { ...withParent.sessions.local["pi-test"], parent: null } } } },
		{ env: { PI_BABYSIT_SUBAGENT: "1", PI_BABYSIT_REAP_AFTER: "100ms" } },
	);
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});

test("a self-exit keeps the notification of a process whose worker died", () => {
	// The worker died before the cleanup (its `dead` state not yet seen by the
	// poller): the kill fails, and the crash must not be recorded as a kill.
	const result = runFakeScenario(
		`
await startSession();
const exits = [];
const realExit = process.exit;
process.exit = (code) => { exits.push(code); };
const started = await call('run', { name: 'dev', command: 'serve', timeout: 'none', continueAfterStart: true });
assert(!started.isError, text(started));
const id = meta('dev').babysitId;
const state = read();
Object.assign(state.sessions.local[id], { state: 'dead', alive: false, exit_code: null });
set({ sessions: state.sessions, killError: { code: 1, stderr: 'error: session ' + id + ' is not running' } });
const all = new Map();
extension({ registerTool() {}, on: (n, h) => all.set(n, [...(all.get(n) ?? []), h]), getActiveTools: () => [], getThinkingLevel: () => 'low', sendMessage() {}, appendUsage() {} });
const emit = async (name, event = {}) => { for (const handler of all.get(name) ?? []) await handler({ type: name, ...event }, ctx); };
await emit('agent_end', { messages: [] });
await emit('agent_settled');
for (const end = Date.now() + 10_000; exits.length === 0 && Date.now() < end; ) await new Promise((resolve) => setTimeout(resolve, 20));
process.exit = realExit;
assert.equal(exits.length, 1, 'no self-exit');
assert(read().calls.some((c) => c.args[0] === 'kill' && c.args.includes(id)), 'the cleanup did not try to kill the process');
assert.notEqual(meta('dev').killNotificationSuppressed, true, 'the dead worker was recorded as a shutdown kill');
`,
		withParent,
		{ env: { PI_BABYSIT_SUBAGENT: "1", PI_BABYSIT_REAP_AFTER: "100ms" } },
	);
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});

test("a self-exit kills its own processes first, while another host's registry does not answer", () => {
	// A reference on a host whose events stream never answers: a registry
	// listing first (as before) used up the whole cleanup bound on it.
	const result = runFakeScenario(
		`
await startSession();
const exits = [];
const realExit = process.exit;
process.exit = (code) => { exits.push(code); };
const started = await call('run', { name: 'dev', command: 'serve', timeout: 'none', continueAfterStart: true });
assert(!started.isError, text(started));
writeMeta('peer', { kind: 'subagent', host: 'gone', parent: 'someone-else', babysitId: 'peer-1', promptOffset: 0 });
set({ hangEvents: ['gone'] });
const all = new Map();
extension({ registerTool() {}, on: (n, h) => all.set(n, [...(all.get(n) ?? []), h]), getActiveTools: () => [], getThinkingLevel: () => 'low', sendMessage() {}, appendUsage() {} });
const emit = async (name, event = {}) => { for (const handler of all.get(name) ?? []) await handler({ type: name, ...event }, ctx); };
await emit('agent_end', { messages: [] });
await emit('agent_settled');
const killed = () => read().sessions.local[meta('dev').babysitId].state === 'killed';
for (const end = Date.now() + 5_000; !killed() && Date.now() < end; ) await new Promise((resolve) => setTimeout(resolve, 20));
assert(killed(), 'the process was not killed within 5s: ' + JSON.stringify(read().calls.map((c) => c.host + ' ' + c.args.join(' '))));
assert.deepEqual(exits, [], 'exited before the cleanup ended');
process.exit = realExit;
`,
		withParent,
		{ env: { PI_BABYSIT_SUBAGENT: "1", PI_BABYSIT_REAP_AFTER: "100ms" } },
	);
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});

test("an agent's budget exit terminates the processes it started without a timeout", () => {
	const result = selfExitScenario(
		"await emit('before_agent_start', { messageType: 'user', prompt: 'Work' }); await emit('turn_start');",
		{ PI_BABYSIT_MAX_TURNS: "1", PI_BABYSIT_TEST_BUDGET_GRACE_MS: "0", PI_BABYSIT_REAP_AFTER: "none" },
	);
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});
