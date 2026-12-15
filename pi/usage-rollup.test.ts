import { expect, test } from "bun:test";
import { runFakeScenario } from "./test-support/fake-babysit.ts";

// The starter's poller charges an agent it started (pi.appendUsage) when it
// sees the agent settle or end: the increase of the session totals the agent
// reports (get_session_stats) since the last charge. A reference, whose
// parent is not this pi, is never charged.
test("the poller rolls the usage of agents started here up into this pi session, once per increase", () => {
	const result = runFakeScenario(`
await startSession();
const stats = (input, cost) => ({ tokens: { input, output: 10, cacheRead: 0, cacheWrite: 0, total: input + 10 }, cost });
const until = async (condition, what) => {
  for (const end = Date.now() + 8_000; !condition() && Date.now() < end; ) await new Promise((resolve) => setTimeout(resolve, 50));
  assert(condition(), what);
};
const settle = (id, text) => {
  const logs = read().logs;
  logs[id] += [{ type: 'agent_start' }, { type: 'message_end', message: { role: 'assistant', content: [{ type: 'text', text }] } }, { type: 'agent_end', messages: [] }, { type: 'agent_settled' }]
    .map((event) => JSON.stringify(event) + '\\n').join('');
  set({ logs });
};
set({ sessionStats: stats(100, 0.5) });
const mine = await call('run', { profile: 'subagent', name: 'mine', task: 'Work' });
assert(!mine.isError, text(mine));
const top = await call('run', { profile: 'subagent', name: 'top', task: 'Work', noParent: true });
assert(!top.isError, text(top));
await new Promise((resolve) => setTimeout(resolve, 600));
assert.deepEqual(usages, [], 'nothing is charged while the agents work');

// Its first settle: the agent is asked for its totals and charged all of them.
settle(meta('mine').babysitId, 'first answer');
settle(meta('top').babysitId, 'first answer');
await until(() => usages.length === 1, 'the settle was not charged: ' + JSON.stringify(usages));
assert.deepEqual(usages[0], {
  kind: 'subagent',
  provider: 'unknown',
  model: 'fake-model',
  usage: { input: 100, output: 10, cacheRead: 0, cacheWrite: 0, totalTokens: 110, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0.5 } },
  note: 'mine',
});
assert.deepEqual(meta('mine').usageCharged, { input: 100, output: 10, cacheRead: 0, cacheWrite: 0, cost: 0.5 });

// The answer is read without usage on the tool result.
const answer = await call('wait', { id: 'mine', timeout: '5s' });
assert(!answer.isError, text(answer));
assert.equal(answer.usage, undefined);

// A later message (from anyone) makes it work and settle again: only the increase is charged.
set({ sessionStats: stats(160, 0.8) });
settle(meta('mine').babysitId, 'second answer');
await until(() => usages.length === 2, 'the second settle was not charged: ' + JSON.stringify(usages));
assert.equal(usages[1].usage.input, 60);
assert.equal(usages[1].usage.totalTokens, 60);
assert(Math.abs(usages[1].usage.cost.total - 0.3) < 1e-9, JSON.stringify(usages[1]));

// The agent ends with nothing new: nothing more is charged, ever.
const state = read(); Object.assign(state.sessions.local[meta('mine').babysitId], { state: 'exited', alive: false, exit_code: 0 }); set(state);
await new Promise((resolve) => setTimeout(resolve, 1_500));
assert.equal(usages.length, 2, JSON.stringify(usages));
assert(usages.every((usage) => usage.note === 'mine'), 'an agent without this pi as parent was charged');
`, {}, { timeoutMs: 40_000 });
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
}, 50_000);

test("an agent that ends is charged its last reported totals", () => {
	const result = runFakeScenario(`
await startSession();
const mine = await call('run', { profile: 'subagent', name: 'mine', task: 'Work' });
assert(!mine.isError, text(mine));
// It was asked for its totals while working, then killed before it settled.
const id = meta('mine').babysitId;
const state = read();
state.logs[id] += JSON.stringify({ type: 'agent_start' }) + '\\n' +
  JSON.stringify({ id: 'pi-babysit-status', type: 'response', command: 'get_session_stats', success: true, data: { tokens: { input: 40, output: 2, cacheRead: 0, cacheWrite: 0, total: 42 }, cost: 0.2 } }) + '\\n';
Object.assign(state.sessions.local[id], { state: 'killed', alive: false });
set(state);
for (const end = Date.now() + 8_000; usages.length === 0 && Date.now() < end; ) await new Promise((resolve) => setTimeout(resolve, 50));
assert.equal(usages.length, 1, JSON.stringify(usages));
assert.equal(usages[0].usage.totalTokens, 42);
assert.equal(usages[0].usage.cost.total, 0.2);
`, {}, { timeoutMs: 30_000 });
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
}, 40_000);
