import { expect, test } from "bun:test";
import { runFakeScenario } from "./test-support/fake-babysit.ts";

const settledTask = '{"type":"agent_start"}\\n{"type":"agent_end","messages":[]}\\n{"type":"agent_settled"}\\n';

test("a follow-up task keeps every session field and resets only per-task state", () => {
	// The follow-up rewrote the metadata from a hand-kept field list, which
	// dropped anything not on it (messageTempDirs today, new fields later).
	const result = runFakeScenario(`
writeMeta('agent', {
	kind: 'subagent', namespace: 'pi/root', babysitId: 'agent-1', name: 'agent', description: 'Review', task: 'first',
	promptOffset: 0, startedAt: Date.now(), timeoutMs: 900_000, deadlineAt: Date.now() + 900_000, reapAfter: '120s',
	messageTempDirs: [{ dir: '/nonexistent/legacy', afterAgentEnd: 9 }], futureField: 'kept',
	budget: { maxTurns: 5 }, budgetWarnedAt: 1, budgetReason: 'r', usageReportedOffset: 0, subagentCollectedOffset: 0,
});
set({ sessions: { local: { 'agent-1': { id: 'agent-1', state: 'running', alive: true } } }, logs: { 'agent-1': '${settledTask}' } });
const sent = await call('send', { id: 'agent', text: 'second', mode: 'task' });
assert(!sent.isError, text(sent));
const after = meta('agent');
assert.equal(after.task, 'second');
assert(after.promptOffset > 0, JSON.stringify(after));
assert.equal(after.futureField, 'kept');
assert.deepEqual(after.messageTempDirs, [{ dir: '/nonexistent/legacy', afterAgentEnd: 9 }]);
for (const key of ['description', 'reapAfter', 'timeoutMs', 'deadlineAt', 'startedAt', 'babysitId', 'namespace']) assert.notEqual(after[key], undefined, key);
assert.deepEqual(after.budget, { maxTurns: 5 });
for (const key of ['budgetWarnedAt', 'budgetReason', 'usageReportedOffset', 'subagentCollectedOffset']) assert.equal(after[key], undefined, key);
`);
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});

test("legacy message temp dirs are cleaned once at session start, not on progress reads", () => {
	// taskProgressOf rewrote the metadata on every read while a legacy entry
	// was kept, from the poller, check and wait alike.
	const result = runFakeScenario(`
const legacy = (name) => { const dir = fs.mkdtempSync(require('node:os').tmpdir() + '/pi-babysit-legacy-' + name + '-'); return dir; };
const runningDir = legacy('running'); const doneDir = legacy('done');
metaRoot = process.env.PI_BABYSIT_DIR + '/fake';
writeMeta('busy', { kind: 'subagent', namespace: 'pi/fake', babysitId: 'busy-1', name: 'busy', task: 't', promptOffset: 0, startedAt: Date.now(), messageTempDirs: [{ dir: runningDir, afterAgentEnd: 5 }] });
writeMeta('old', { kind: 'subagent', namespace: 'pi/fake', babysitId: 'old-1', name: 'old', task: 't', promptOffset: 0, startedAt: Date.now(), remoteTerminalState: 'exited', remoteExitCode: 0, subagentCollectedOffset: 0, messageTempDirs: [{ dir: doneDir, afterAgentEnd: 5 }] });
set({ sessions: { local: { 'busy-1': { id: 'busy-1', state: 'running', alive: true }, 'old-1': { id: 'old-1', state: 'exited', alive: false, exit_code: 0 } } }, logs: { 'busy-1': '{"type":"agent_start"}\\n{"type":"agent_end","messages":[]}\\n' } });
await startSession();
assert(!fs.existsSync(doneDir), 'a stopped worker keeps its legacy temp dir');
assert.equal(meta('old').messageTempDirs, undefined);
assert(fs.existsSync(runningDir), 'a running worker lost its legacy temp dir');
const inode = () => fs.statSync(metaFile('busy')).ino;
const before = inode();
for (let i = 0; i < 3; i++) assert(!(await call('check', { id: 'busy' })).isError);
assert.equal(inode(), before, 'reading progress rewrote the metadata');
fs.rmSync(runningDir, { recursive: true, force: true });
`);
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});
