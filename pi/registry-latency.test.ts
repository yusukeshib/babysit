import { expect, test } from "bun:test";
import { runFakeScenario } from "./test-support/fake-babysit.ts";

test("a gone host with only finished sessions does not stall runs, listings, kills or notifications", () => {
	// Full listings (status refresh after every run and kill, the refresh
	// before each notification, babysit_check lists, quit) contacted every
	// registry ever used. A host that silently drops packets made each of
	// them wait for the registry connect timeout (30s).
	const result = runFakeScenario(`
await startSession();
ctx.mode = 'tui';
writeMeta('old', { kind: 'process', host: 'gone', namespace: 'pi/fake', babysitId: 'old-1', name: 'old', description: 'Old remote run', command: 'true', notified: true, startedAt: Date.now() - 600_000, timeoutMs: 60_000, remoteTerminalState: 'exited', remoteExitCode: 0 });
set({ hangEvents: ['gone'] });
const started = Date.now();
const run = await call('run', { name: 'local', command: 'true', continueAfterStart: true });
assert(!run.isError, text(run));
const listed = await call('check', { state: 'all' });
assert(!listed.isError, text(listed));
assert.match(text(listed), /old/);
const other = await call('run', { name: 'other', command: 'sleep 9', continueAfterStart: true });
assert(!other.isError, text(other));
assert(!(await call('kill', { id: 'other' })).isError);
const state = read(); Object.assign(state.sessions.local[meta('local').babysitId], { state: 'exited', alive: false, exit_code: 0 }); set(state);
for (const until = Date.now() + 8_000; messages.length === 0 && Date.now() < until; ) await new Promise((resolve) => setTimeout(resolve, 100));
assert.equal(messages.length, 1, 'the local completion was not delivered');
assert.match(JSON.stringify(messages[0]), /local/);
await hooks.get('session_shutdown')({ reason: 'quit' }, ctx);
assert(Date.now() - started < 12_000, 'took ' + (Date.now() - started) + 'ms');
assert.deepEqual(read().calls.filter((c) => c.host === 'gone').map((c) => c.args.join(' ')), []);
`, {}, { timeoutMs: 60_000 });
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
}, 70_000);

test("subagent budget enforcement does not hold back process notifications", () => {
	// The poll tick awaited budget enforcement before notifying: a steer whose
	// acknowledgement takes seconds delayed every unrelated completion.
	const result = runFakeScenario(`
metaRoot = process.env.PI_BABYSIT_DIR + '/fake';
writeMeta('agent', { kind: 'subagent', namespace: 'pi/fake', babysitId: 'agent-1', name: 'agent', task: 't', promptOffset: 0, budget: { maxTurns: 1 }, startedAt: Date.now() });
writeMeta('job', { kind: 'process', namespace: 'pi/fake', babysitId: 'job-1', name: 'job', command: 'true', notified: false, startedAt: Date.now() });
set({
	sessions: { local: { 'agent-1': { id: 'agent-1', state: 'running', alive: true }, 'job-1': { id: 'job-1', state: 'exited', alive: false, exit_code: 0 } } },
	logs: { 'agent-1': '{"type":"turn_start"}\\n{"type":"turn_start"}\\n' },
	expectDelayMs: 4000,
});
const started = Date.now();
await startSession();
for (const until = Date.now() + 10_000; messages.length === 0 && Date.now() < until; ) await new Promise((resolve) => setTimeout(resolve, 50));
assert.equal(messages.length, 1, 'no notification');
const elapsed = Date.now() - started;
assert(elapsed < 3_000, 'notification waited for budget enforcement: ' + elapsed + 'ms');
for (const until = Date.now() + 6_000; !meta('agent').budgetExceededAt && Date.now() < until; ) await new Promise((resolve) => setTimeout(resolve, 50));
assert(meta('agent').budgetExceededAt, 'the budget was not enforced');
assert(read().calls.some((c) => c.args[0] === 'send' && c.args.at(-1).includes('Hard budget reached')), 'no steer sent');
`);
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});

test("quit kills sessions started by own commands concurrently and accepts a dead tracked worker", () => {
	const result = runFakeScenario(`
await startSession();
const run = await call('run', { name: 'server', command: 'serve', timeout: 'none', continueAfterStart: true });
assert(!run.isError, text(run));
const state = read();
// Sessions the tracked server's command started (babysit records it as their parent).
for (const id of ['manual-1', 'manual-2', 'manual-3']) state.sessions.local[id] = { id, state: 'running', alive: true, parent: meta('server').babysitId };
// Every kill takes 1.5s; the tracked worker turns out to have no live
// supervisor left (dead) once killed.
state.killDelayMs = 1500; state.killResult = { state: 'running', alive: false, exit_code: null };
set(state);
const errors = []; const original = console.error; console.error = (...args) => errors.push(args.join(' '));
const started = Date.now();
try { await hooks.get('session_shutdown')({ reason: 'quit' }, ctx); } finally { console.error = original; }
const elapsed = Date.now() - started;
// Concurrent: about 1.5s for the untracked kills plus 1.5s for the tracked
// one; one after another the untracked kills alone take 4.5s.
assert(elapsed < 4_500, 'untracked kills ran one after another: ' + elapsed + 'ms');
for (const id of ['manual-1', 'manual-2', 'manual-3']) assert.equal(read().calls.filter((c) => c.args[0] === 'kill' && c.args.includes(id)).length, 1, id);
assert.deepEqual(errors, []);
assert.equal(meta('server').killNotificationSuppressed, true, 'a dead worker after the quit kill would notify on resume');
`);
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});
