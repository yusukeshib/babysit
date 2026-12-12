import { expect, test } from "bun:test";
import { runFakeScenario } from "./test-support/fake-babysit.ts";

test("user text and patterns that start with - reach babysit as values", () => {
	// Without `--`, clap read `send ... -h` as its help flag (exit 0, so the tool
	// reported "Sent" although nothing was typed) and rejected "--yes",
	// "--- PASS" and a `--grep` value such as "-> ready".
	const result = runFakeScenario(`
const started = await call('run', { name: 'repl', command: 'cat', continueAfterStart: true });
assert(!started.isError, JSON.stringify(started));
const calls = (command) => read().calls.filter((c) => c.args[0] === command);
for (const input of ['-h', '--yes', '-1']) {
	const sent = await call('send', { id: 'repl', text: input });
	assert(!sent.isError, input + ': ' + text(sent));
	assert.deepEqual(calls('send').at(-1).args.slice(-2), ['--', input]);
}
assert(!(await call('send', { id: 'repl', text: '--', noNewline: true })).isError);
assert.deepEqual(calls('send').at(-1).args.slice(-3), ['--no-newline', '--', '--']);
const keyed = await call('send', { id: 'repl', keys: ['Enter'] });
assert(!keyed.isError, text(keyed));

const searched = await call('check', { id: 'repl', pattern: '-> ready' });
assert(!searched.isError, text(searched));
assert(calls('log').some((c) => c.args.includes('--grep=-> ready')), JSON.stringify(calls('log')));

set({ expect: { code: 0 } });
const matched = await call('wait', { id: 'repl', expect: '--- PASS', timeout: '5s' });
assert(!matched.isError, text(matched));
assert.deepEqual(calls('expect').at(-1).args.slice(-2), ['--', '--- PASS']);
`);
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});

test("expect waits keep zero and sub-second limits finite and exact", () => {
	// The expect path rounded its limit to whole seconds: "0s" became
	// `--timeout 0s`, which babysit reads as no timeout at all.
	const result = runFakeScenario(`
assert(!(await call('run', { name: 'server', command: 'serve', continueAfterStart: true })).isError);
const limits = [];
for (const timeout of ['0s', '0ms', '200ms', '2s']) {
	const waited = await call('wait', { id: 'server', expect: 'listening', timeout });
	assert.equal(waited.details.timedOut, true, timeout + ': ' + text(waited));
	const args = read().calls.filter((c) => c.args[0] === 'expect').at(-1).args;
	limits.push(args[args.indexOf('--timeout') + 1]);
}
assert.deepEqual(limits, ['1ms', '1ms', '200ms', '2000ms']);
`);
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});

test("an expect failure is reported with babysit's error instead of 'still running, wait again'", () => {
	const result = runFakeScenario(`
assert(!(await call('run', { name: 'server', command: 'serve', continueAfterStart: true })).isError);
set({ expect: { code: 1, stderr: 'Error: invalid expect regex\\n\\nCaused by:\\n    look-around, including look-ahead and look-behind, is not supported' } });
const failed = await call('wait', { id: 'server', expect: 'listening (?=on)', timeout: '5s' });
assert(failed.isError, text(failed));
assert.match(text(failed), /invalid expect regex/);
assert.match(text(failed), /look-around/);
assert.doesNotMatch(text(failed), /wait backend returned/);
assert.equal(failed.details.timedOut, false);

// A session that ends before the pattern still reports the exit.
const babysitId = meta('server').babysitId;
const state = read(); Object.assign(state.sessions.local[babysitId], { state: 'exited', alive: false, exit_code: 3 }); state.expect = { code: 1, stderr: 'babysit: session ' + babysitId + ' ended before matching /listening/' };
set(state);
const ended = await call('wait', { id: 'server', expect: 'listening', timeout: '5s' });
assert.match(text(ended), /exited with code 3 before \\/listening\\/ appeared\\./);
assert.doesNotMatch(text(ended), /Waiting for the pattern failed/);
`);
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});
