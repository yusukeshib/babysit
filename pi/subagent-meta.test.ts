import { expect, test } from "bun:test";
import { runFakeScenario } from "./test-support/fake-babysit.ts";

const settledTask = '{"type":"agent_start"}\\n{"type":"agent_end","messages":[]}\\n{"type":"agent_settled"}\\n';

test("a follow-up task keeps every session field and resets only per-task state", () => {
	// The follow-up rewrote the metadata from a hand-kept field list, which
	// dropped anything not on it.
	const result = runFakeScenario(`
writeMeta('agent', {
	kind: 'subagent', parent: 'pi-test', babysitId: 'agent-1', name: 'agent', description: 'Review', task: 'first',
	promptOffset: 0, startedAt: Date.now(), timeoutMs: 900_000, deadlineAt: Date.now() + 900_000, reapAfter: '120s',
	futureField: 'kept',
	budget: { maxTurns: 5 }, usageCharged: { input: 1, output: 1, cacheRead: 0, cacheWrite: 0, cost: 0.1 }, subagentCollectedOffset: 0,
});
set({ sessions: { local: { 'agent-1': { id: 'agent-1', state: 'running', alive: true } } }, logs: { 'agent-1': '${settledTask}' } });
const sent = await call('send', { id: 'agent', text: 'second', mode: 'task' });
assert(!sent.isError, text(sent));
const after = meta('agent');
assert.equal(after.task, 'second');
assert(after.promptOffset > 0, JSON.stringify(after));
assert.equal(after.futureField, 'kept');
for (const key of ['description', 'reapAfter', 'timeoutMs', 'deadlineAt', 'startedAt', 'babysitId', 'parent']) assert.notEqual(after[key], undefined, key);
// The roll-up charges session totals, so they outlive a task.
assert.deepEqual(after.usageCharged, { input: 1, output: 1, cacheRead: 0, cacheWrite: 0, cost: 0.1 });
assert.deepEqual(after.budget, { maxTurns: 5 });
for (const key of ['subagentCollectedOffset', 'subagentNotifiedOffset']) assert.equal(after[key], undefined, key);
`);
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});

test("reading subagent progress does not rewrite its metadata", () => {
const result = runFakeScenario(`
metaRoot = process.env.PI_BABYSIT_DIR + '/fake';
writeMeta('busy', { kind: 'subagent', namespace: 'pi/fake', babysitId: 'busy-1', name: 'busy', task: 't', promptOffset: 0, startedAt: Date.now() });
set({ sessions: { local: { 'busy-1': { id: 'busy-1', state: 'running', alive: true } } }, logs: { 'busy-1': '{"type":"agent_start"}\\n{"type":"agent_end","messages":[]}\\n' } });
await startSession();
const inode = () => fs.statSync(metaFile('busy')).ino;
const before = inode();
for (let i = 0; i < 3; i++) assert(!(await call('check', { id: 'busy' })).isError);
assert.equal(inode(), before, 'reading progress rewrote the metadata');
`);
expect(result.status, result.stdout + result.stderr).toBe(0);
expect(result.stdout).toContain("scenario passed");
});
