import { expect, test } from "bun:test";
import installSelfReaper, { exitAfterCleanup } from "./self-reap.ts";
import { runFakeScenario } from "./test-support/fake-babysit.ts";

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
	const hooks = new Map<string, Array<(event: unknown) => void>>();
	const order: string[] = [];
	const installed = installSelfReaper(
		{ on: (name: string, handler: (event: unknown) => void) => hooks.set(name, [...(hooks.get(name) ?? []), handler]) } as never,
		{ graceMs: 10, beforeExit: async () => void order.push("cleanup"), exit: (code) => order.push(`exit ${code}`) },
	);
	expect(installed).toBe(true);
	const emit = (name: string, event: Record<string, unknown> = {}) => {
		for (const handler of hooks.get(name) ?? []) handler({ type: name, ...event });
	};
	const parked = [{
		role: "toolResult",
		toolName: "babysit_run",
		content: [{ type: "text", text: "Process started (id: build). [notify-on-exit]\nLog: x" }],
		details: { id: "build", kind: "process", status: "started" },
	}];
	emit("agent_end", { messages: parked });
	emit("agent_settled");
	await new Promise((resolve) => setTimeout(resolve, 40));
	expect(order).toEqual([]);
	emit("before_agent_start");
	emit("agent_end", { messages: [] });
	emit("agent_settled");
	await new Promise((resolve) => setTimeout(resolve, 40));
	expect(order).toEqual(["cleanup", "exit 0"]);
	expect(installSelfReaper({ on() {} } as never, { graceMs: null })).toBe(false);
});

/**
 * An agent's own pi (PI_BABYSIT_SUBAGENT=1) started a process without a
 * timeout, then exits on its own: the process is killed before the exit.
 * process.exit is replaced to observe the exit; `trigger` drives the second
 * extension instance's hooks (all handlers, in order).
 */
function selfExitScenario(trigger: string, env: Record<string, string>) {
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
		{},
		{ env: { PI_BABYSIT_SUBAGENT: "1", ...env } },
	);
}

test("an agent's idle reap terminates the processes it started without a timeout", () => {
	const result = selfExitScenario(
		"await emit('agent_end', { messages: [] }); await emit('agent_settled');",
		{ PI_BABYSIT_REAP_AFTER: "100ms" },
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
