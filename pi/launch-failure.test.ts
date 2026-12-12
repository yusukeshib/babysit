import { expect, test } from "bun:test";
import { runFakeScenario } from "./test-support/fake-babysit.ts";

// babysit exits non-zero with an error on stderr when the wrapped command
// cannot be started (for example a missing binary or working directory), and
// keeps an exited record (127/126/1) with the error as its note.
const notStarted = {
	code: 1,
	stderr: "Error: failed to start the command of session `x`: No such file or directory (os error 2)",
	record: { state: "exited", alive: false, exit_code: 127, note: "babysit: failed to start the command: No such file or directory (os error 2)" },
};

test("a command babysit cannot start is reported as a launch failure with babysit's error", () => {
	const result = runFakeScenario(`
const failure = ${JSON.stringify(notStarted)};
set({ run: failure });
for (const args of [{ name: 'bg', continueAfterStart: true }, { name: 'fg', foreground: true }]) {
	const started = await call('run', { command: 'make', cwd: '/does/not/exist', ...args });
	assert(started.isError, JSON.stringify(started));
	assert.match(text(started), /^Failed to start process: Launch on this machine failed and is not tracked: Error: failed to start the command of session .x.: No such file or directory/);
	assert.doesNotMatch(text(started), /inspect it there/);
	assert.equal(meta(args.name), null, 'a failed launch must not be tracked');
}
const agent = await call('run', { profile: 'subagent', name: 'agent', task: 't' });
assert(agent.isError, JSON.stringify(agent));
assert.match(text(agent), /^Failed to spawn subagent: Launch on this machine failed and is not tracked: Error: failed to start the command/);
assert.equal(meta('agent'), null);

// Locally there is no transport that could lose the reply: exit 255 is not
// read as "the launch may have succeeded".
set({ run: { ...failure, code: 255 } });
const local255 = await call('run', { name: 'local255', command: 'make', continueAfterStart: true });
assert(local255.isError, JSON.stringify(local255));
assert.match(text(local255), /Error: failed to start the command/);
assert.equal(meta('local255'), null);

// Over SSH, exit 255 consults the registry. A record of a command that could
// not start is a failed launch, not a lost reply.
const remote = await call('run', { host: 'alpha', name: 'remote', command: 'make', continueAfterStart: true });
assert(remote.isError, JSON.stringify(remote));
assert.match(text(remote), /Launch on alpha failed and is not tracked: babysit: failed to start the command: No such file or directory/);
assert.doesNotMatch(text(remote), /inspect it there/);
assert.equal(meta('remote'), null);

// A record that exited with another note started: the lost reply is recovered.
set({ run: { code: 255, stderr: 'Connection to alpha closed by remote host.', record: { state: 'exited', alive: false, exit_code: 0, note: 'babysit supervisor: could not remove the control socket' } } });
const quick = await call('run', { host: 'alpha', name: 'quick', command: 'true', continueAfterStart: true });
assert(meta('quick'), JSON.stringify(quick));

// A lost reply for a command that did start is still recovered.
set({ run: { code: 255, stderr: 'Connection to alpha closed by remote host.', record: { state: 'running', alive: true } } });
const lost = await call('run', { host: 'alpha', name: 'lost', command: 'make', continueAfterStart: true });
assert(!lost.isError, JSON.stringify(lost));
assert(meta('lost'));
`, {}, { env: { PI_BABYSIT_INTERNAL_SUBAGENT_DEPTH: "0", PI_BABYSIT_INTERNAL_SUBAGENT_MAX_DEPTH: "1" } });
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});
