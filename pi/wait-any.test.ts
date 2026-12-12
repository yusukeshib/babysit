import { expect, test } from "bun:test";
import { runFakeScenario } from "./test-support/fake-babysit.ts";

test("mode any reports every session that finished instead of claiming and dropping losers", () => {
	// Both processes exit together. Each waiter claims its completion before
	// reading output (slow here), so the loser of the race used to be claimed,
	// its result thrown away, and its automatic notification suppressed.
	const result = runFakeScenario(`
for (const name of ['test', 'lint']) {
	const started = await call('run', { name, command: 'true', continueAfterStart: true });
	assert(!started.isError, JSON.stringify(started));
}
const test = meta('test').babysitId; const lint = meta('lint').babysitId;
set({ waitExit: { [test]: 0, [lint]: 1 }, logDelayMs: 1000 });
const waited = await call('wait', { ids: ['test', 'lint'], mode: 'any' });
const body = text(waited);
const reported = [waited.details.first.id, ...(waited.details.alsoFinished ?? []).map((o) => o.id)].sort();
for (const id of ['lint', 'test']) {
	assert(reported.includes(id) || meta(id).notified !== true, id + ' was claimed but not reported: ' + body);
}
assert.deepEqual(reported, ['lint', 'test'], body);
assert(body.includes('output of ' + test) && body.includes('output of ' + lint), body);
assert.match(body, /also finished: /);
assert.deepEqual(waited.details.remaining, []);
assert.equal(waited.isError, true, 'lint exited 1');
`);
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});

test("parked-turn detection counts processes reported as also finished", async () => {
	const { isParked } = await import("./self-reap.ts");
	const started = (id: string) => ({
		role: "toolResult",
		toolName: "babysit_run",
		content: [{ type: "text", text: `Process started (id: ${id}). [notify-on-exit]\nLog: x` }],
		details: { id, kind: "process", status: "started" },
	});
	const anyWait = {
		role: "toolResult",
		toolName: "babysit_wait",
		details: { first: { id: "test", kind: "exited" }, alsoFinished: [{ id: "lint", kind: "exited" }] },
	};
	expect(isParked([started("test"), started("lint"), anyWait])).toBe(false);
	expect(isParked([started("test"), started("lint"), { ...anyWait, details: { first: anyWait.details.first } }])).toBe(true);
});
