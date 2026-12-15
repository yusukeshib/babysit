import { expect, test } from "bun:test";
import { runFakeScenario } from "./test-support/fake-babysit.ts";

const ev = (event: unknown) => `${JSON.stringify(event)}\n`;
const task = [
	ev({ id: "p1", type: "response", command: "prompt", success: true, data: { disposition: "started" } }),
	ev({ type: "agent_start" }),
	ev({ type: "message_end", message: { role: "user", content: "Review" } }),
	ev({ type: "message_end", message: { role: "assistant", content: [{ type: "text", text: "Reviewed." }] } }),
	ev({ type: "agent_end", messages: [] }),
	ev({ type: "agent_settled" }),
].join("");
const settledAt = Date.parse("2026-12-15T12:00:00Z");
const peer = { id: "peer", state: "running", alive: true, parent: "someone-else", cmd: ["pi", "--mode", "rpc"] };

test("inspecting a reference that owes nothing leaves no resident log stream", () => {
	const result = runFakeScenario(`
await startSession();
const checked = await call('check', { id: 'peer', host: 'local' });
assert(!checked.isError, text(checked));
assert.match(text(checked), /Reviewed\\./);
await call('check', { id: 'peer' });
const follows = read().calls.filter((c) => c.args[0] === 'log' && c.args.includes('--follow'));
assert.deepEqual(follows, [], 'a resident follower was started for a reference');
// One-shot reads stay incremental.
const reads = read().calls.filter((c) => c.args[0] === 'log' && !c.args.includes('--skip-json') && !c.args.includes('--timestamps'));
assert(reads.length >= 1, JSON.stringify(read().calls));
`, { sessions: { local: { peer } }, logs: { peer: task }, timestamps: { peer: [[0, Buffer.byteLength(task), settledAt]] } });
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});

for (const oldTimestamps of [false, true]) {
	test(`a settle time is read for its line only${oldTimestamps ? ", or as before from a babysit that rejects that" : ""}`, () => {
		const result = runFakeScenario(`
await startSession();
const latest = await call('wait', { id: 'peer', host: 'local', latest: true, timeout: '5s' });
assert(!latest.isError, text(latest));
assert.equal(latest.details.latest.settledAt, ${settledAt});
const reads = read().calls.filter((c) => c.args[0] === 'log' && c.args.includes('--timestamps'));
const settle = ${Buffer.byteLength(task) - Buffer.byteLength(ev({ type: "agent_settled" }))};
assert.equal(reads[0].args[reads[0].args.indexOf('--since') + 1], String(settle));
assert.equal(reads[0].args[reads[0].args.indexOf('--until') + 1], String(${Buffer.byteLength(task)}));
assert.equal(reads.length, ${oldTimestamps ? 2 : 1}, JSON.stringify(reads));
${oldTimestamps ? "assert(!reads[1].args.includes('--until'));" : ""}
`, { sessions: { local: { peer } }, logs: { peer: task }, timestamps: { peer: [[0, Buffer.byteLength(task), settledAt]] }, oldTimestamps });
		expect(result.status, result.stdout + result.stderr).toBe(0);
		expect(result.stdout).toContain("scenario passed");
	});
}
