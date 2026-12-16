import { afterEach, expect, test } from "bun:test";
import { World, sleep, until } from "./test-support/e2e.ts";

// End-to-end tests of independent agents: the real babysit binary, real
// `pi --mode rpc` agents loading this checkout's pi-babysit, and a scripted
// fake model (test-support/fake-provider.ts) instead of a model service. The
// test drives a top-level agent ("lead", started without a parent as a user
// would) over RPC; every further agent is started by an agent's own tool call.

let world: World | undefined;
afterEach(() => {
	world?.close();
	world = undefined;
});

const run = (args: Record<string, unknown>) => ({ name: "babysit_run", args: { description: "E2E agent", profile: "subagent", timeout: "5m", ...args } });

test("killing the middle agent and changing its child's parent leaves the task running", async () => {
	world = new World();
	world.scripts({
		lead: [{ tools: [run({ name: "mid", task: "FAKE_SCRIPT:mid", reapAfter: "none" })] }, { text: "started mid" }],
		mid: [{ tools: [run({ name: "leaf", task: "FAKE_SCRIPT:leaf", reapAfter: "none" })] }, { text: "started leaf" }],
		leaf: [{ gate: "leaf", text: "leaf done" }],
	});
	const lead = world.startAgent("lead");
	await world.prompt(lead, "lead");
	const mid = await world.idOf("mid");
	await world.settled(mid);
	const leaf = await world.idOf("leaf");

	expect(world.record(lead)?.parent ?? null).toBeNull();
	expect(world.record(mid)?.parent).toBe(lead);
	expect(world.record(leaf)?.parent).toBe(mid);

	expect(world.bs(["kill", "-s", mid]).code).toBe(0);
	await until(() => world!.record(mid)?.state !== "running", "mid to end");
	await sleep(3_000);
	expect(world.record(leaf)?.state).toBe("running");
	expect(world.record(lead)?.state).toBe("running");

	// The lead can take the orphan's parent link without interrupting its pending RPC task.
	const changed = world.bs(["parent", "-s", leaf, lead, "--json"]);
	expect(JSON.parse(changed.stdout)).toEqual({ id: leaf, parent: lead });
	expect(world.record(leaf)).toMatchObject({ id: leaf, parent: lead, state: "running" });
	expect((await world.rpc(leaf, { type: "get_state" })).isStreaming).toBe(true);
	world.openGate("leaf");
	await world.settled(leaf);
	expect(lastAnswer(world, leaf)).toBe("leaf done");

	world.scripts({
		collect: [
			{ tools: [{ name: "babysit_wait", args: { description: "Read the leaf's answer", id: leaf, latest: true, timeout: "20s" } }] },
			{ text: "read" },
		],
	});
	await world.prompt(lead, "collect");
	expect(world.toolResults(lead, "babysit_wait").at(-1)).toContain("leaf done");
}, 90_000);

test("an agent that keeps working past its hard budget steers itself at 80 %, then exits with code 1 after the grace, and babysit_check shows why", async () => {
	world = new World({ budgetGraceMs: 2_000 });
	world.scripts({
		lead: [{ tools: [run({ name: "spender", task: "FAKE_SCRIPT:spender", reapAfter: "none", maxTurns: 5 })] }, { text: "started" }],
		// Ignores every steering message: one more tool call per turn, forever.
		spender: [{ tools: [{ name: "babysit_check", args: { description: "Look around" } }], delayMs: 100, repeat: true }],
		"lead-check": [{ tools: [{ name: "babysit_check", args: { description: "Check spender", id: "spender" } }] }, { text: "checked" }],
	});
	const lead = world.startAgent("lead");
	await world.prompt(lead, "lead");
	const spender = await world.idOf("spender");
	const ended = await until(() => {
		const record = world!.record(spender);
		return record && record.state !== "running" ? record : undefined;
	}, "spender to exit", 60_000);
	expect(ended.state).toBe("exited");
	expect(ended.exit_code).toBe(1);

	const events = world.events(spender);
	const limitAt = (limit: string) => events.findIndex((event) =>
		event.type === "message_end" && event.message?.customType === "pi-babysit-limit" && event.message?.details?.limit === limit);
	const turnsBefore = (index: number) => events.slice(0, index).filter((event) => event.type === "turn_start").length;
	const soft = limitAt("budget-soft");
	const hard = limitAt("budget-hard");
	expect(soft).toBeGreaterThan(-1);
	expect(hard).toBeGreaterThan(soft);
	expect(events[soft].message.details.reason).toBe("4 turns reached 80% of maxTurns 5");
	expect(events[hard].message.details.reason).toBe("5 turns reached maxTurns 5");
	// The model ignored the hard steer and kept working until the grace ended.
	expect(events.filter((event) => event.type === "turn_start").length).toBeGreaterThan(turnsBefore(hard) + 3);
	// It exited no earlier than the grace after the hard steer.
	expect(Date.parse(ended.last_change!) - events[hard].message.timestamp).toBeGreaterThanOrEqual(2_000);
	const status = events.find((event) => event.type === "extension_ui_request" && event.method === "setStatus" && event.statusKey === "pi-babysit-budget");
	expect(status?.statusText).toBe("Subagent budget exceeded: 5 turns reached maxTurns 5");

	await world.prompt(lead, "lead-check");
	const checked = world.toolResults(lead, "babysit_check").at(-1) ?? "";
	expect(checked).toContain("Subagent budget exceeded: 5 turns reached maxTurns 5");
}, 90_000);

test("an idle agent reaps itself after its reapAfter", async () => {
	world = new World();
	world.scripts({
		lead: [{ tools: [run({ name: "napper", task: "FAKE_SCRIPT:napper", reapAfter: "3s" })] }, { text: "started" }],
		napper: [{ text: "napper done" }],
	});
	const lead = world.startAgent("lead");
	await world.prompt(lead, "lead");
	const napper = await world.idOf("napper");
	await world.settled(napper);
	const settledAt = Date.now();
	expect(world.record(napper)?.state).toBe("running");
	const ended = await until(() => {
		const record = world!.record(napper);
		return record && record.state !== "running" ? record : undefined;
	}, "napper to reap itself", 30_000);
	expect(Date.now() - settledAt).toBeGreaterThanOrEqual(2_000);
	expect(ended.state).toBe("exited");
	expect(ended.exit_code).toBe(0);
	expect(lastAnswer(world, napper)).toBe("napper done");
}, 60_000);

test("any agent reads another agent's latest answer, labeled with the agent that asked", async () => {
	world = new World();
	world.scripts({
		lead: [{ tools: [run({ name: "worker", task: "FAKE_SCRIPT:worker", reapAfter: "none" })] }, { text: "started" }],
		worker: [{ text: "worker answer one" }],
	});
	const lead = world.startAgent("lead");
	await world.prompt(lead, "lead");
	const worker = await world.idOf("worker");
	await world.settled(worker);

	// Another top-level agent, which neither started nor messaged the worker.
	world.scripts({
		reader: [
			{ tools: [{ name: "babysit_check", args: { description: "Read the worker", id: worker } }] },
			{ tools: [{ name: "babysit_wait", args: { description: "Read the worker", id: worker, latest: true, timeout: "20s" } }] },
			{ text: "read" },
		],
	});
	const reader = world.startAgent("reader");
	await world.prompt(reader, "reader");
	const label = `(host local, session ${lead})`;
	const checked = world.toolResults(reader, "babysit_check").at(-1) ?? "";
	expect(checked).toContain("worker answer one");
	expect(checked).toContain(label);
	const waited = world.toolResults(reader, "babysit_wait").at(-1) ?? "";
	expect(waited).toContain("worker answer one");
	expect(waited).toContain(label);
}, 60_000);

test("the usage of agents an agent started rolls up into its session totals, a grandchild included; an agent without a parent is not charged", async () => {
	world = new World();
	world.scripts({
		lead: [
			{
				tools: [
					run({ name: "mid", task: "FAKE_SCRIPT:mid", reapAfter: "none" }),
					run({ name: "loner", task: "FAKE_SCRIPT:loner", reapAfter: "none", noParent: true }),
				],
				usage: { input: 1_000, output: 1, cost: 0.5 },
			},
			{ text: "started", usage: { input: 2_000, output: 2, cost: 0.25 } },
		],
		mid: [
			{ tools: [run({ name: "leaf", task: "FAKE_SCRIPT:leaf", reapAfter: "none", foreground: true })], usage: { input: 30_000, output: 3, cost: 0.125 } },
			{ gate: "mid-answer", text: "mid done", usage: { input: 40_000, output: 4, cost: 0.0625 } },
		],
		leaf: [{ text: "leaf done", usage: { input: 500_000, output: 5, cost: 1 } }],
		loner: [{ text: "loner done", usage: { input: 6_000_000, output: 6, cost: 2 } }],
	});
	const lead = world.startAgent("lead");
	await world.prompt(lead, "lead");
	const mid = await world.idOf("mid");
	const leaf = await world.idOf("leaf");
	const loner = await world.idOf("loner");
	expect(world.record(loner)?.parent ?? null).toBeNull();
	await world.settled(leaf);
	await world.settled(loner);
	const leafTotals = await world.totals(leaf);
	expect(leafTotals).toMatchObject({ input: 500_000, output: 5 });

	// The middle agent is charged its child's totals while it still works.
	let midTotals = await world.totals(mid);
	for (const end = Date.now() + 30_000; midTotals.input - ownUsage(world, mid).input !== leafTotals.input && Date.now() < end; ) {
		await sleep(250);
		midTotals = await world.totals(mid);
	}
	expect(charged(midTotals, ownUsage(world, mid))).toEqual({ input: leafTotals.input, output: leafTotals.output });
	expect(midTotals.cost - ownUsage(world, mid).cost).toBeCloseTo(leafTotals.cost, 9);

	world.openGate("mid-answer");
	await world.settled(mid);
	midTotals = await world.totals(mid);
	expect(midTotals).toMatchObject({ input: 30_000 + 40_000 + 500_000, output: 3 + 4 + 5 });

	// The lead is charged exactly the middle agent's totals, never the loner's.
	let leadTotals = await world.totals(lead);
	for (const end = Date.now() + 30_000; leadTotals.input - ownUsage(world, lead).input !== midTotals.input && Date.now() < end; ) {
		await sleep(250);
		leadTotals = await world.totals(lead);
	}
	// Nothing more arrives later (no double charge, no loner).
	await sleep(6_000);
	leadTotals = await world.totals(lead);
	const leadOwn = ownUsage(world, lead);
	expect(charged(leadTotals, leadOwn)).toEqual({ input: midTotals.input, output: midTotals.output });
	expect(leadTotals.cost - leadOwn.cost).toBeCloseTo(midTotals.cost, 9);
	expect(await world.totals(loner)).toMatchObject({ input: 6_000_000, output: 6 });
}, 120_000);

test("every agent reports busy in babysit list while a run is in progress and idle once it settles, an aborted run included", async () => {
	world = new World();
	world.scripts({
		lead: [{ tools: [run({ name: "child", task: "FAKE_SCRIPT:child", reapAfter: "none" })] }, { gate: "lead", text: "lead done" }],
		child: [{ gate: "never", text: "never sent" }],
	});
	const activity = (id: string) => world!.record(id)?.activity;
	const becomes = (id: string, wanted: "busy" | "idle") =>
		until(() => activity(id) === wanted, () => `${id} to report ${wanted} (now ${activity(id) ?? "none"})`);

	// A top-level agent, started without a parent as babysit-app does: idle
	// from session start.
	const lead = world.startAgent("lead");
	await becomes(lead, "idle");
	await world.rpc(lead, { type: "prompt", message: "FAKE_SCRIPT:lead" });
	await becomes(lead, "busy");

	// An agent it started reports its own activity too, and an aborted run
	// (Esc in babysit-app) leaves it idle although its task goes on.
	const child = await world.idOf("child");
	await becomes(child, "busy");
	await world.rpc(child, { type: "abort" });
	await becomes(child, "idle");

	// The lead's run is still held on its gate until it is opened.
	expect(activity(lead)).toBe("busy");
	world.openGate("lead");
	await world.settled(lead);
	await becomes(lead, "idle");

	// A session that ended reports no activity.
	expect(world.bs(["kill", "-s", child]).code).toBe(0);
	const ended = await until(() => {
		const record = world!.record(child);
		return record && record.state !== "running" ? record : undefined;
	}, "child to end");
	expect(ended.activity).toBeUndefined();
}, 90_000);

/** Text of the last assistant message in a session's log. */
function lastAnswer(w: World, id: string): string | undefined {
	const message = w.events(id).filter((event) => event.type === "message_end" && event.message?.role === "assistant").at(-1)?.message;
	return message?.content?.filter((block: { type: string }) => block.type === "text").map((block: { text: string }) => block.text).join("\n");
}

/** Sum of the usage of a session's own assistant messages. */
function ownUsage(w: World, id: string): { input: number; output: number; cost: number } {
	const total = { input: 0, output: 0, cost: 0 };
	for (const event of w.events(id)) {
		if (event.type !== "message_end" || event.message?.role !== "assistant" || !event.message.usage) continue;
		total.input += event.message.usage.input;
		total.output += event.message.usage.output;
		total.cost += event.message.usage.cost.total;
	}
	return total;
}

/** Tokens in `totals` beyond the session's own messages. */
function charged(totals: { input: number; output: number }, own: { input: number; output: number }): { input: number; output: number } {
	return { input: totals.input - own.input, output: totals.output - own.output };
}
