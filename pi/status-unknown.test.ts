import { expect, test } from "bun:test";
import { resolveKillConfirmation } from "./index.ts";
import { runFakeScenario } from "./test-support/fake-babysit.ts";

test("a kill whose status lookup failed is unverified, not a vanished session", () => {
	const unknown = resolveKillConfirmation("agent", null, undefined, "ts://beta: connection reset");
	expect(unknown).toEqual({ confirmed: false, error: "Kill could not be verified: the status of agent is unknown (ts://beta: connection reset)." });
	const both = resolveKillConfirmation("agent", "kill failed", undefined, "ts://beta: connection reset");
	expect(both.confirmed).toBe(false);
	expect(!both.confirmed && both.error).toContain("babysit kill reported: kill failed");
	// A terminal state still confirms; a missing session (no lookup error) is reported as before.
	expect(resolveKillConfirmation("agent", null, "killed", "ignored")).toEqual({ confirmed: true });
	expect(resolveKillConfirmation("agent", null, undefined)).toEqual({ confirmed: false, error: "Kill could not be verified: session agent disappeared." });
});

// A foreground run that steering ends while the registry cannot be read:
// the unknown status is not an exit, so the start is parked at once instead
// of waiting again for an exit that cannot be observed.
test("a foreground run that steering ends while its status is unknown is parked, not waited on", () => {
	const result = runFakeScenario(
		`
await startSession();
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
let pending = false;
ctx.hasPendingMessages = () => pending;
set({ waitHang: true });
const run = call('run', { name: 'dev', command: 'serve', foreground: true, pty: false });
for (const end = Date.now() + 5_000; !meta('dev') && Date.now() < end; ) await sleep(20);
assert(meta('dev'), 'the process did not start');
await sleep(300);
// The connection to the registry is lost, and every call fails.
set({ hostDown: { local: true }, dropEvents: ['local'] });
await sleep(500);
hooks.get('input')({ type: 'input', text: 'change of plan', source: 'rpc', streamingBehavior: 'steer' });
const before = read().calls.length;
pending = true;
const result = await Promise.race([run, sleep(15_000).then(() => null)]);
const waits = read().calls.slice(before).filter((c) => c.args[0] === 'wait');
const calls = JSON.stringify(read().calls.map((c) => c.args.join(' ')));
assert.deepEqual(waits, [], 'waited again for the exit after the steering: ' + calls);
// The tool call has no signal of its own: steering must not end the attached process.
assert(!read().calls.some((c) => c.args[0] === 'kill'), 'the steering killed the attached process: ' + calls);
assert(result, 'the foreground run did not return after the steering');
assert(!result.isError, text(result));
assert.match(text(result), /keeps running in the background/);
assert.equal(result.details.status, 'started');
assert.equal(result.details.steeringPending, true);
`,
		{},
		{ timeoutMs: 40_000 },
	);
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
}, 50_000);

// An agent on a remote host whose registry cannot be read (a tailnet blip, an
// events stream restarted by `babysit upgrade`): its status is unknown, never
// "exited", and its task is not collected until its answer is really read.
test("a wait on an agent whose host is unreachable keeps waiting instead of reporting an exit", () => {
	const result = runFakeScenario(
		`
await startSession();
const ev = (event) => JSON.stringify(event) + '\\n';
const prompt = ev({ id: 'p1', type: 'response', command: 'prompt', success: true, data: { disposition: 'started' } });
set({
	sessions: { 'ts://beta': { 'agent-abc123': { id: 'agent-abc123', state: 'running', alive: true, parent: 'pi-test', cmd: ['pi', '--mode', 'rpc'] } } },
	logs: { 'agent-abc123': prompt },
	hostDown: { 'ts://beta': true },
});
writeMeta('agent', { kind: 'subagent', parent: 'pi-test', host: 'ts://beta', babysitId: 'agent-abc123', task: 'Work', promptOffset: prompt.length, startedAt: Date.now() });

// A permanent outage: a bounded wait times out and names the transport error.
const down = await call('wait', { id: 'agent', timeout: '1s' });
assert.equal(down.details.timedOut, true, text(down));
assert.doesNotMatch(text(down), /EXITED/);
assert.match(text(down), /status of agent agent is unknown .*connection reset by peer/);
assert.equal(meta('agent').subagentCollectedOffset, undefined);
const latest = await call('wait', { id: 'agent', latest: true, timeout: '1s' });
assert.equal(latest.details.timedOut, true, text(latest));
assert.equal(meta('agent').subagentCollectedOffset, undefined);

// Sending and killing report the unknown status instead of a missing session.
const sent = await call('send', { id: 'agent', text: 'Status?' });
assert(sent.isError, text(sent));
assert.match(text(sent), /unknown/i);
assert.doesNotMatch(text(sent), /missing|not running/);
const killed = await call('kill', { id: 'agent' });
assert(killed.isError, text(killed));
assert.match(text(killed), /the status of agent is unknown/);
assert.doesNotMatch(text(killed), /disappeared/);
assert.equal(meta('agent').subagentCollectedOffset, undefined);

// A transient outage: the agent answers while its host is unreachable for a
// few more calls; the wait reports that answer and only then collects it.
const logs = read().logs;
logs['agent-abc123'] += ev({ type: 'agent_start' })
	+ ev({ type: 'message_end', message: { role: 'user', content: 'Work' } })
	+ ev({ type: 'message_end', message: { role: 'assistant', content: [{ type: 'text', text: 'All done.' }] } })
	+ ev({ type: 'agent_end', messages: [] }) + ev({ type: 'agent_settled' });
set({ logs, hostDown: { 'ts://beta': 3 } });
const answered = await call('wait', { id: 'agent', timeout: '20s' });
assert(!answered.isError, text(answered));
assert.match(text(answered), /^Agent agent answered/);
assert.match(text(answered), /All done\\./);
assert.equal(meta('agent').subagentCollectedOffset, prompt.length);
await hooks.get('session_shutdown')({ reason: 'reload' }, ctx);
`,
		{},
		{ timeoutMs: 60_000 },
	);
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
}, 70_000);
