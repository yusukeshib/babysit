import { expect, test } from "bun:test";
import { FAKE_PI_SESSION, runFakeScenario } from "./test-support/fake-babysit.ts";

test("tools resolve ids by host: tracked ids, babysit ids of tracked sessions, adopted references, and missing ids", () => {
	const result = runFakeScenario(`
const started = await call('run', { name: 'build', command: 'sleep 30', continueAfterStart: true });
assert(!started.isError, JSON.stringify(started));
const babysitId = meta('build').babysitId;
assert.notEqual(babysitId, 'build');
const commands = (name) => read().calls.filter((c) => c.args[0] === name);

// A tracked Pi id without host: today's behavior.
const checked = await call('check', { id: 'build' });
assert(!checked.isError, JSON.stringify(checked));

// The babysit id of a tracked session names that session (no second entry).
const byBabysitId = await call('check', { id: babysitId });
assert(!byBabysitId.isError, JSON.stringify(byBabysitId));
assert.equal(meta(babysitId), null, 'no reference entry for a tracked session');

// Missing: the error names the host, and nothing reaches babysit.
const killsBefore = commands('kill').length;
const missing = await call('kill', { id: 'nope-1' });
assert(missing.isError, JSON.stringify(missing));
assert.match(text(missing), /No session nope-1 on this machine/);
const missingRemote = await call('wait', { id: 'nope-2', host: 'ts://alpha', timeout: '1s' });
assert(missingRemote.isError, JSON.stringify(missingRemote));
assert.match(text(missingRemote), /No session nope-2 on ts:\\/\\/alpha/);
assert.equal(commands('kill').length, killsBefore);
const badHost = await call('check', { id: 'build', host: '--help' });
assert(badHost.isError && /Invalid host/.test(text(badHost)), JSON.stringify(badHost));

// An untracked session on another host is adopted as a reference.
const foreign = await call('check', { id: 'other-proc', host: 'ts://alpha' });
assert(!foreign.isError, JSON.stringify(foreign));
assert.deepEqual(
  { kind: meta('other-proc').kind, parent: meta('other-proc').parent, host: meta('other-proc').host, babysitId: meta('other-proc').babysitId, notified: meta('other-proc').notified, description: meta('other-proc').description },
  { kind: 'process', parent: null, host: 'ts://alpha', babysitId: 'other-proc', notified: true, description: 'Other build' },
);
assert(commands('log').some((c) => c.host === 'ts://alpha' && c.args.includes('other-proc')), 'the log came from the session host');

// Even after reparenting to this pi, an adopted agent is a reference.
const agent = await call('check', { id: 'other-agent' });
assert(!agent.isError, JSON.stringify(agent));
assert.equal(meta('other-agent').kind, 'subagent');
assert.equal(meta('other-agent').parent, null);
assert.equal(meta('other-agent').promptOffset, Buffer.byteLength(read().logs['other-agent']));
assert.equal(meta('other-agent').subagentCollectedOffset, meta('other-agent').promptOffset);

// The default listing marks references; sessions started here are not marked.
const listed = await call('check', { state: 'all' });
assert.match(text(listed), /other-proc +\\[process host=ts:\\/\\/alpha reference\\]/);
assert.match(text(listed), /other-agent +\\[subagent reference\\]/);
assert.match(text(listed), /build +\\[process\\] /);

// Explicit kill reaches a reference (and only then).
const killed = await call('kill', { id: 'other-proc', host: 'ts://alpha' });
assert(!killed.isError, JSON.stringify(killed));
assert.equal(read().sessions['ts://alpha']['other-proc'].state, 'killed');
const own = await call('kill', { id: 'build' });
assert(!own.isError, JSON.stringify(own));
assert.equal(read().sessions.local[babysitId].state, 'killed');

// A babysit id that equals a Pi id this session uses for another session is refused.
set({ sessions: { ...read().sessions, 'ts://beta': { build: { id: 'build', state: 'running', alive: true, cmd: ['sleep', '1'] } } } });
const clash = await call('check', { id: 'build', host: 'ts://beta' });
assert(clash.isError && /already uses "build"/.test(text(clash)), JSON.stringify(clash));
`, {
		sessions: {
			local: { "other-agent": { id: "other-agent", state: "running", alive: true, parent: FAKE_PI_SESSION, cmd: ["/usr/local/bin/pi", "--mode", "rpc"], title: "Their agent" } },
			"ts://alpha": { "other-proc": { id: "other-proc", state: "running", alive: true, parent: "x", cmd: ["sh", "-c", "make"], title: "Other build", started_at: "2026-12-14T00:00:00Z" } },
		},
		logs: { "other-agent": '{"type":"agent_settled"}\n' },
	});
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});
