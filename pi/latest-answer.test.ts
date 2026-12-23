import { expect, test } from "bun:test";
import {
	captureTimeAt,
	emptyTaskScan,
	formatLatestAnswer,
loggedLineBytes,
	parseTaskSlice,
	scanTaskBoundaries,
	senderLine,
	senderLineOf,
} from "./index.ts";
import { runFakeScenario } from "./test-support/fake-babysit.ts";

const ev = (event: Record<string, unknown>, eol = "\n") => JSON.stringify(event) + eol;
const marker = (line: string) => `\x1b_babysit-skip:${Buffer.byteLength(line)}\x1b\\\n`;

test("task starts are accepted prompts that start a run, at exact offsets across skip markers", () => {
	const prompt = ev({ id: "a", type: "response", command: "prompt", success: true, data: { disposition: "started" } }, "\r\n");
	const update = ev({ type: "message_update", assistantMessageEvent: { type: "text_delta", delta: "x".repeat(500) } });
	const lines = [
		ev({ type: "response", command: "get_state", success: true, data: {} }),
		prompt,
		ev({ type: "agent_start" }),
		update,
		ev({ type: "agent_settled" }),
		// Neither a rejected, a queued nor a handled prompt starts a task.
		ev({ id: "b", type: "response", command: "prompt", success: false, error: "busy" }),
		ev({ id: "c", type: "response", command: "prompt", success: true, data: { disposition: "queued" } }),
		ev({ id: "d", type: "response", command: "prompt", success: true, data: { disposition: "handled" } }),
		// Older pi answers without a disposition.
		ev({ id: "e", type: "response", command: "prompt", success: true }),
		ev({ type: "agent_start" }),
	];
	const offsetAfter = (count: number) => Buffer.byteLength(lines.slice(0, count).join(""));
	// babysit elides the skipped line; the marker keeps its length.
	const text = lines.map((line) => (line === update ? marker(line) : line)).join("");
	const scan = emptyTaskScan();
	// A partial last line is left for the next read.
	scanTaskBoundaries(scan, `${text}{"type":"agent_sett`);
	expect(scan.offset).toBe(offsetAfter(lines.length));
	expect(scan.starts).toEqual([offsetAfter(2), offsetAfter(9)]);
	expect(scan.lastSettle).toBe(offsetAfter(5));
	expect(scan.idle).toBe(false);
	scanTaskBoundaries(scan, ev({ type: "agent_settled" }));
	expect(scan.idle).toBe(true);
	expect(scan.lastSettle).toBe(offsetAfter(lines.length) + Buffer.byteLength(ev({ type: "agent_settled" })));
	expect(scan.starts).toEqual([offsetAfter(2), offsetAfter(9)]);
});

test("a task slice gives its answer, first message line and the line where it settled", () => {
	const sender = senderLine({ title: "Old lead", host: "ts://devbox-05", session: "lead-1" });
	const lines = [
		ev({ type: "agent_start" }),
		ev({ type: "message_end", message: { role: "user", content: [{ type: "text", text: `${sender}\n\nDo the work` }] } }),
		ev({ type: "message_end", message: { role: "user", content: "a steering message" } }),
		ev({ type: "message_end", message: { role: "assistant", content: [{ type: "text", text: "Done." }] } }),
		ev({ type: "agent_end", messages: [] }),
		ev({ type: "agent_settled" }),
		ev({ type: "agent_start" }),
		ev({ type: "message_end", message: { role: "assistant", content: [{ type: "text", text: "Later run." }] } }),
	];
	const start = 1000;
	const { progress, settle } = parseTaskSlice(Buffer.from(lines.join("")), start);
	expect(progress.finalText).toBe("Done.");
	expect(progress.firstMessageLine).toBe(sender);
	expect(senderLineOf(progress.firstMessageLine)).toBe(sender);
	const before = Buffer.byteLength(lines.slice(0, 5).join(""));
	expect(settle).toEqual({ start: start + before, end: start + before + Buffer.byteLength(lines[5]) });
	// A string-content first message without a sender line.
	const human = parseTaskSlice(Buffer.from(ev({ type: "message_end", message: { role: "user", content: "hi\nthere" } })), 0);
	expect(human.progress.firstMessageLine).toBe("hi");
	expect(senderLineOf(human.progress.firstMessageLine)).toBeUndefined();
	expect(parseTaskSlice(Buffer.from(lines.slice(0, 4).join("")), 0).settle).toBeUndefined();
});

test("capture times and the latest-answer label", () => {
	const rows = [[0, 10, 1_000], [10, 5, 2_000], ["x", 1, 3]];
	expect(captureTimeAt(rows, 9)).toBe(1_000);
	expect(captureTimeAt(rows, 10)).toBe(2_000);
	expect(captureTimeAt(rows, 15)).toBeUndefined();
	expect(captureTimeAt(undefined, 0)).toBeUndefined();
	const settledAt = Date.parse("2026-12-15T13:00:00Z");
	expect(formatLatestAnswer({ start: 5, sender: "Message from agent \"a\" (host local, session s):", settledAt, body: "Answer", ok: true }, settledAt + 90_000))
		.toBe('asked by: Message from agent "a" (host local, session s):\nsettled: 2026-12-15T13:00:00Z (1m30s ago)\n\nAnswer');
	expect(formatLatestAnswer({ start: 5, body: "Answer", ok: true })).toBe("asked by: no sender line\nsettled: at an unknown time\n\nAnswer");
});

test("any agent's latest answer is read with babysit_check and babysit_wait latest, whoever asked", () => {
	const oldLead = senderLine({ title: "Old lead", host: "ts://devbox-05", session: "old-lead" });
	const taskA = [
		ev({ id: "pi-babysit-1", type: "response", command: "prompt", success: true, data: { disposition: "started" } }),
		ev({ type: "agent_start" }),
		ev({ type: "message_end", message: { role: "user", content: [{ type: "text", text: `${oldLead}\n\nReview the API` }] } }),
		ev({ type: "message_end", message: { role: "assistant", content: [{ type: "text", text: "The API is fine." }] } }),
		ev({ type: "agent_end", messages: [] }),
		ev({ type: "agent_settled" }),
	].join("");
	const getState = ev({ type: "response", command: "get_state", success: true, data: {} });
	const promptB = ev({ id: "app-1", type: "response", command: "prompt", success: true, data: { disposition: "started" } });
	const taskB = [
		getState,
		promptB,
		ev({ type: "agent_start" }),
		ev({ type: "message_end", message: { role: "user", content: [{ type: "text", text: "Also check the docs" }] } }),
		ev({ type: "message_update", assistantMessageEvent: { type: "text_delta", delta: "Docs" } }),
		ev({ type: "message_end", message: { role: "assistant", content: [{ type: "text", text: "Docs are stale." }] } }),
		ev({ type: "agent_end", messages: [] }),
		ev({ type: "agent_settled" }),
	].join("");
	const a = Buffer.byteLength(taskA);
	const b = Buffer.byteLength(taskB);
	const settledA = Date.parse("2026-12-15T12:00:00Z");
	const settledB = Date.parse("2026-12-15T12:30:00Z");
	const result = runFakeScenario(`
const ev = (event) => JSON.stringify(event) + '\\n';
const calls = () => read().calls.length;

// Adopted by host and babysit id: what it said before is readable.
const checked = await call('check', { id: 'peer', host: 'local' });
assert(!checked.isError, JSON.stringify(checked));
assert.match(text(checked), /--- latest answer \\(its most recent settled task, whoever asked\\) ---\\nasked by: no sender line\\nsettled: 2026-12-15T12:30:00Z \\(/);
assert.match(text(checked), /Docs are stale\\./);
assert.doesNotMatch(text(checked), /API is fine|starting up/);
assert.match(text(checked), /idle \\(follow-up/);
assert.deepEqual(checked.details.latest, { start: ${a + Buffer.byteLength(getState) + Buffer.byteLength(promptB)}, sender: null, settledAt: ${settledB}, ok: true });

// The default wait keeps today's behavior: nothing is owed to this pi.
const idle = await call('wait', { id: 'peer', timeout: '5s' });
assert.match(text(idle), /Agent peer is idle/);
const before = { ...meta('peer') };
const latest = await call('wait', { id: 'peer', latest: true, timeout: '5s' });
assert(!latest.isError, JSON.stringify(latest));
assert.match(text(latest), /^Latest answer of agent peer\\. Message it with babysit_send/);
assert.match(text(latest), /asked by: no sender line\\nsettled: 2026-12-15T12:30:00Z/);
assert.match(text(latest), /Docs are stale\\./);
assert.equal(latest.details.latest.settledAt, ${settledB});
// It collects nothing.
assert.deepEqual(meta('peer'), before);

// A new task starts: until it settles, the latest settled task is the one before.
const logs = read().logs;
logs.peer += ev({ id: 'app-2', type: 'response', command: 'prompt', success: true, data: { disposition: 'started' } })
	+ ev({ type: 'agent_start' })
	+ ev({ type: 'message_end', message: { role: 'user', content: [{ type: 'text', text: ${JSON.stringify(`${oldLead}\n\nFix the docs`)} }] } });
set({ logs });
const busyCheck = await call('check', { id: 'peer' });
assert.match(text(busyCheck), /working/);
assert.match(text(busyCheck), /Docs are stale\\./);
const busy = await call('wait', { id: 'peer', latest: true, timeout: '1s' });
assert.equal(busy.details.timedOut, true, JSON.stringify(busy));

// Once it settles, that task is the latest answer, labeled with its sender line.
const logs2 = read().logs;
logs2.peer += ev({ type: 'message_end', message: { role: 'assistant', content: [{ type: 'text', text: 'Docs fixed.' }] } })
	+ ev({ type: 'agent_end', messages: [] }) + ev({ type: 'agent_settled' });
set({ logs: logs2 });
const fixed = await call('wait', { id: 'peer', latest: true, timeout: '5s' });
assert(!fixed.isError, JSON.stringify(fixed));
assert(text(fixed).includes(${JSON.stringify(`asked by: ${oldLead}
settled: at an unknown time`)}), text(fixed));
assert.match(text(fixed), /Docs fixed\\./);
// The scan is incremental: only the new bytes were read.
const scans = read().calls.filter((c) => c.args[0] === 'log' && c.args.includes('--skip-json'));
assert(scans.length >= 4, JSON.stringify(scans));
assert(Number(scans.at(-1).args[scans.at(-1).args.indexOf('--since') + 1]) > 0);

// After this pi messages it, latest waits for this pi's own reply: someone
// else's task is not reported as the answer to it.
const sent = await call('send', { id: 'peer', text: 'What next?' });
assert(!sent.isError, JSON.stringify(sent));
const logs3 = read().logs;
logs3.peer += ev({ type: 'agent_start' })
	+ ev({ type: 'message_end', message: { role: 'user', content: [{ type: 'text', text: 'Message from agent "Lead agent" (host local, session lead-pi):\\n\\nWhat next?' }] } })
	+ ev({ type: 'message_end', message: { role: 'assistant', content: [{ type: 'text', text: 'Next: release.' }] } })
	+ ev({ type: 'agent_end', messages: [] }) + ev({ type: 'agent_settled' });
set({ logs: logs3 });
const own = await call('wait', { id: 'peer', latest: true, timeout: '5s' });
assert(!own.isError, JSON.stringify(own));
assert.match(text(own), /^Agent peer answered/);
assert.match(text(own), /Next: release\\./);
assert.equal(own.details.latest, undefined);
assert.equal(meta('peer').subagentCollectedOffset, meta('peer').promptOffset);
// Collected: latest now reports the latest task, this pi's own, with its sender line.
const again = await call('wait', { id: 'peer', latest: true, timeout: '5s' });
assert.match(text(again), /asked by: Message from agent "Lead agent" \\(host local, session lead-pi\\):/);
assert.match(text(again), /Next: release\\./);
`, {
		sessions: {
			local: {
				"lead-pi": { id: "lead-pi", state: "running", alive: true, parent: null, cmd: ["pi", "--mode", "rpc"], title: "Lead agent" },
				peer: { id: "peer", state: "running", alive: true, parent: "gone-lead", cmd: ["pi", "--mode", "rpc"], title: "Peer agent" },
			},
		},
		logs: { peer: taskA + taskB },
		timestamps: { peer: [[0, a, settledA], [a, b, settledB]] },
	}, { env: { BABYSIT_SESSION_ID: "lead-pi" } });
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});

test("an exited agent's latest answer is still read; one with no settled task says so", () => {
	const task = [
		ev({ id: "x", type: "response", command: "prompt", success: true }),
		ev({ type: "agent_start" }),
		ev({ type: "message_end", message: { role: "assistant", content: [{ type: "text", text: "Final words." }] } }),
		ev({ type: "agent_end", messages: [] }),
		ev({ type: "agent_settled" }),
	].join("");
	const result = runFakeScenario(`
const done = await call('wait', { id: 'gone', host: 'local', latest: true, timeout: '5s' });
assert(!done.isError, JSON.stringify(done));
assert.match(text(done), /^Latest answer of agent gone \\(state=exited; a later task, if any, did not settle\\)\\./);
assert.match(text(done), /Final words\\./);
const none = await call('wait', { id: 'empty', host: 'local', latest: true, timeout: '5s' });
assert(none.isError, JSON.stringify(none));
assert.match(text(none), /Agent empty has no settled task in its log/);
const idle = await call('wait', { id: 'fresh', host: 'local', latest: true, timeout: '5s' });
assert(!idle.isError, JSON.stringify(idle));
assert.match(text(idle), /Agent fresh is idle and has no settled task in its log/);
const check = await call('check', { id: 'fresh' });
assert.match(text(check), /\\(no settled task in its log yet\\)/);
assert.match(text(check), /nothing since this Pi session last messaged or adopted it/);
`, {
		sessions: {
			local: {
				gone: { id: "gone", state: "exited", alive: false, exit_code: 0, parent: null, cmd: ["pi", "--mode", "rpc"] },
				empty: { id: "empty", state: "exited", alive: false, exit_code: 1, parent: null, cmd: ["pi", "--mode", "rpc"] },
				fresh: { id: "fresh", state: "running", alive: true, parent: null, cmd: ["pi", "--mode", "rpc"] },
			},
		},
		logs: { gone: task, empty: "", fresh: "" },
	});
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});

test("a lost-output marker counts as the bytes it stands for", () => {
	const lost = "\x1b_babysit-lost:1000\x1b\\";
	const line = `ab${lost}cd${lost}`;
	expect(loggedLineBytes(line, Buffer.byteLength(line) + 1)).toBe(2 + 1000 + 2 + 1000 + 1);
	expect(loggedLineBytes("\x1b_babysit-skip:42\x1b\\", 99)).toBe(42);
	expect(loggedLineBytes("plain", 6)).toBe(6);
	const scan = emptyTaskScan();
	scanTaskBoundaries(scan, `x${lost}\n`);
	expect(scan.offset).toBe(1 + 1000 + 1);
});
