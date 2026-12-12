import { expect, test } from "bun:test";
import { runFakeScenario } from "./test-support/fake-babysit.ts";

test("kill and wait refuse ids that are not sessions of this Pi session", () => {
	// The registry is shared with other Pi sessions and manual use: kill and wait
	// used to run `babysit kill/wait -s <id>` for any id, killing a foreign
	// session, or a tracked one addressed by its babysit id.
	const result = runFakeScenario(`
const started = await call('run', { name: 'build', command: 'sleep 30', continueAfterStart: true });
assert(!started.isError, JSON.stringify(started));
const babysitId = meta('build').babysitId;
assert.notEqual(babysitId, 'build');
const commandsBefore = read().calls.filter((c) => ['kill', 'wait'].includes(c.args[0])).length;

const foreign = await call('kill', { id: 'foreign-1' });
assert(foreign.isError, JSON.stringify(foreign));
assert.match(text(foreign), /No session foreign-1 in this Pi session/);
assert.equal(read().sessions.local['foreign-1'].state, 'running');

const byBabysitId = await call('kill', { id: babysitId });
assert(byBabysitId.isError, JSON.stringify(byBabysitId));
assert.match(text(byBabysitId), /babysit id of session build; the tools take the session id "build"/);
assert.equal(read().sessions.local[babysitId].state, 'running');
assert(!meta('build').notificationPaused);

const waited = await call('wait', { id: 'foreign-1', timeout: '1s' });
assert(waited.isError, JSON.stringify(waited));
assert.match(text(waited), /No session foreign-1/);
const multi = await call('wait', { ids: ['build', 'foreign-1'], timeout: '1s' });
assert(multi.isError, JSON.stringify(multi));
assert.match(text(multi), /No session foreign-1/);
assert.equal(read().calls.filter((c) => ['kill', 'wait'].includes(c.args[0])).length, commandsBefore, 'no kill or wait reached babysit');

const killed = await call('kill', { id: 'build' });
assert(!killed.isError, JSON.stringify(killed));
assert.equal(read().sessions.local[babysitId].state, 'killed');
`, { sessions: { local: { "foreign-1": { id: "foreign-1", state: "running", alive: true } } } });
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});
