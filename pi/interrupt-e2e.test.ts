import { afterEach, expect, test } from "bun:test";
import { World, sleep, until } from "./test-support/e2e.ts";

// End-to-end tests for interrupted tasks (see e2e.ts): an aborted run (an Esc
// in babysit-app, a compaction) interrupts an agent's task without ending it,
// and a foreground babysit_run returns when steering is queued.

let world: World | undefined;
afterEach(() => {
	world?.close();
	world = undefined;
});

const run = (args: Record<string, unknown>) => ({ name: "babysit_run", args: { description: "E2E agent", profile: "subagent", timeout: "5m", ...args } });
const leadWait = { tools: [{ name: "babysit_wait", args: { description: "Collect worker", id: "worker", timeout: "3s" } }] };

function readyNotifications(w: World, id: string): string[] {
	return w.events(id)
		.filter((event) => event.type === "message_end" && event.message?.customType === "pi-babysit-subagent-ready")
		.map((event) => String(event.message.content));
}

const workerNotes = (w: World, lead: string) => readyNotifications(w, lead).filter((note) => note.includes("- worker "));

async function appRpc(w: World, id: string, rpcId: string, command: Record<string, unknown>): Promise<any> {
	w.send(id, { ...command, id: rpcId });
	return until(() => w.events(id).find((event) => event.type === "response" && event.id === rpcId), `response ${rpcId}`, 15_000);
}

/** The agent's latest run has settled (no run started since). */
async function idle(w: World, id: string): Promise<void> {
	await until(
		() => w.events(id).filter((event) => event.type === "agent_start" || event.type === "agent_settled").at(-1)?.type === "agent_settled",
		`${id} to be idle`,
		30_000,
	);
}

/** Start a lead whose worker writes a first answer, then hangs in its next model call. */
async function hungWorker(): Promise<{ w: World; lead: string; worker: string }> {
	const w = new World();
	world = w;
	w.scripts({
		lead: [{ tools: [run({ name: "worker", task: "FAKE_SCRIPT:worker", reapAfter: "none" })] }, { text: "started" }],
		worker: [
			{ text: "Let me pull the analysis files.", tools: [{ name: "babysit_check", args: { description: "List sessions" } }] },
			// A model call that never returns by itself: steering queues behind it.
			{ gate: "never", text: "never" },
		],
		"lead-wait": [leadWait, { text: "waited" }],
	});
	const lead = w.startAgent("lead");
	await w.prompt(lead, "lead");
	const worker = await w.idOf("worker");
	await until(() => w.events(worker).some((event) => event.type === "tool_execution_end" && event.toolName === "babysit_check"), "the worker's first step", 30_000);
	await sleep(500);
	return { w, lead, worker };
}

async function leadWaitResult(w: World, lead: string): Promise<string> {
	await idle(w, lead);
	await w.prompt(lead, "lead-wait", 30_000);
	return w.toolResults(lead, "babysit_wait").at(-1) ?? "";
}

test("babysit-app's Esc (steer queued, clear_queue, abort, prompt again) interrupts the task; the resumed run ends it", async () => {
	const { w, lead, worker } = await hungWorker();
	w.scripts({ human: [{ gate: "human", text: "answer to the human" }] });

	const queued = await appRpc(w, worker, "babysit-app-x-out-1", { type: "prompt", message: "FAKE_SCRIPT:human", streamingBehavior: "steer" });
	expect(queued.data?.disposition).toBe("queued");
	const cleared = await appRpc(w, worker, "babysit-app-x-clear-queue-1", { type: "clear_queue" });
	expect(cleared.data?.steering?.length).toBe(1);
	await appRpc(w, worker, "babysit-app-x-abort-1", { type: "abort" });
	const started = await appRpc(w, worker, "babysit-app-x-out-2", { type: "prompt", message: "FAKE_SCRIPT:human" });
	expect(started.data?.disposition).toBe("started");
	expect(w.events(worker).filter((event) => event.type === "agent_settled").map((event) => event.aborted)).toEqual([true]);

	// The task is not finished: no notification, and a wait times out.
	await sleep(4_000);
	expect(workerNotes(w, lead)).toEqual([]);
	const waiting = await leadWaitResult(w, lead);
	expect(waiting).toContain("wait timed out");
	expect(waiting).toContain("working after 1 interruption");

	// The human's run settles: that ends the task, labeled as resumed by the human.
	w.openGate("human");
	const note = await until(() => workerNotes(w, lead)[0], "the worker's settle notification", 30_000);
	expect(note).toContain("task settled after 1 interruption; resumed by: \"FAKE_SCRIPT:human\"");
	const answered = await leadWaitResult(w, lead);
	expect(answered).toContain("Agent worker answered after 1 interruption; resumed by: \"FAKE_SCRIPT:human\"");
	expect(answered).toContain("answer to the human");
}, 120_000);

test("a compaction (as compact_context does) interrupts the task; babysit_send resumes the same task", async () => {
	const { w, lead, worker } = await hungWorker();
	w.scripts({
		resume: [{ text: "resumed and done" }],
		"lead-resume": [{ tools: [{ name: "babysit_send", args: { description: "Resume worker", id: "worker", text: "FAKE_SCRIPT:resume" } }] }, { text: "sent" }],
	});
	// pi-agent-controls' compact_context calls ctx.compact(), which aborts the
	// run; RPC `compact` takes the same path.
	w.send(worker, { type: "compact", id: "e2e-compact" });
	await until(() => w.events(worker).some((event) => event.type === "compaction_end"), "the compaction to end", 30_000);
	expect(w.events(worker).filter((event) => event.type === "agent_settled").map((event) => event.aborted)).toEqual([true]);

	await sleep(4_000);
	expect(workerNotes(w, lead)).toEqual([]);
	const waiting = await leadWaitResult(w, lead);
	expect(waiting).toContain("wait timed out");
	expect(waiting).toContain("still interrupted");

	// An idle interrupted agent gets a prompt that continues the task (steering
	// would only queue).
	await idle(w, lead);
	await w.prompt(lead, "lead-resume", 30_000);
	expect(w.toolResults(lead, "babysit_send").at(-1)).toContain("it resumes its interrupted task");
	const note = await until(() => workerNotes(w, lead)[0], "the worker's settle notification", 30_000);
	expect(note).toContain("task settled after 1 interruption; resumed by: \"Message from agent");
	const answered = await leadWaitResult(w, lead);
	expect(answered).toContain("Agent worker answered after 1 interruption");
	expect(answered).toContain("resumed and done");
}, 120_000);

test("steering returns a foreground babysit_run early; the process keeps running and its exit is notified once", async () => {
	const w = new World();
	world = w;
	w.scripts({
		lead: [{ tools: [run({ name: "worker", task: "FAKE_SCRIPT:worker", reapAfter: "none" })] }, { text: "started" }],
		worker: [
			{ text: "Let me pull the analysis files.", tools: [{ name: "babysit_run", args: { description: "long wait", name: "longwait", command: "sleep 8", foreground: true, timeout: "5m" } }] },
			{ text: "worker task done" },
		],
		human: [{ text: "answer to the human" }],
		"lead-wait": [leadWait, { text: "waited" }],
	});
	const lead = w.startAgent("lead");
	await w.prompt(lead, "lead");
	const worker = await w.idOf("worker");
	await until(() => w.events(worker).some((event) => event.type === "tool_execution_start" && event.toolName === "babysit_run"), "the worker's foreground run", 30_000);
	const longwait = await w.idOf("longwait");
	await sleep(500);

	const queued = await appRpc(w, worker, "babysit-app-y-out-1", { type: "prompt", message: "FAKE_SCRIPT:human", streamingBehavior: "steer" });
	expect(queued.data?.disposition).toBe("queued");
	const returned = await until(() => w.toolResults(worker, "babysit_run").at(-1), "the foreground run to return", 10_000);
	expect(returned).toContain("keeps running in the background");
	expect(w.record(longwait)?.state).toBe("running");

	// The human's answer ends a run parked on the process: the task is not done.
	await until(() => w.events(worker).some((event) => event.type === "agent_settled"), "the worker's run to settle", 30_000);
	expect(w.events(worker).filter((event) => event.type === "agent_settled").map((event) => event.aborted)).toEqual([false]);
	expect(w.record(longwait)?.state).toBe("running");
	expect(workerNotes(w, lead)).toEqual([]);

	// The exit is notified exactly once; the run it starts ends the task.
	const note = await until(() => workerNotes(w, lead)[0], "the worker's settle notification", 30_000);
	expect(note).toContain("task settled;");
	expect(note).not.toContain("interruption");
	await sleep(2_000);
	const exits = w.events(worker).filter((event) => event.type === "message_end" && event.message?.customType === "pi-babysit-process-end");
	expect(exits.length).toBe(1);
	expect(w.record(longwait)?.state).not.toBe("running");
}, 120_000);
