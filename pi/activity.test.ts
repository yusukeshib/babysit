import { expect, test } from "bun:test";
import { createActivityReporter, type Activity } from "./index.ts";
import { runFakeScenario } from "./test-support/fake-babysit.ts";

type Result = { code: number; stderr: string };

/** A scripted `babysit activity` writer whose calls end when the test says. */
function fakeWriter() {
	const calls: { activity: Activity; finish: (result: Result | Error) => void }[] = [];
	let inFlight = 0;
	let maxInFlight = 0;
	const write = (activity: Activity) => {
		inFlight++;
		maxInFlight = Math.max(maxInFlight, inFlight);
		return new Promise<Result>((resolve, reject) => {
			calls.push({
				activity,
				finish: (result) => {
					inFlight--;
					if (result instanceof Error) reject(result);
					else resolve(result);
				},
			});
		});
	};
	return { calls, write, maxInFlight: () => maxInFlight };
}

const ok = { code: 0, stderr: "" };
const tick = () => new Promise((resolve) => setTimeout(resolve, 0));

test("activity reports are fire-and-forget, one call at a time, and the last state wins", async () => {
	const fake = fakeWriter();
	const reporter = createActivityReporter(fake.write);

	// report returns at once, before the call ends.
	reporter.report("idle");
	expect(fake.calls.map((c) => c.activity)).toEqual(["idle"]);

	// Requests while a call runs wait for it; only the latest is written next.
	reporter.report("busy");
	reporter.report("idle");
	reporter.report("busy");
	expect(fake.calls.length).toBe(1);
	fake.calls[0].finish(ok);
	await tick();
	expect(fake.calls.map((c) => c.activity)).toEqual(["idle", "busy"]);
	fake.calls[1].finish(ok);
	await reporter.flushed();
	expect(fake.maxInFlight()).toBe(1);

	// What the last successful call wrote is not written again.
	reporter.report("busy");
	await reporter.flushed();
	expect(fake.calls.length).toBe(2);

	// Requests that end at the state being written add no call.
	reporter.report("idle");
	reporter.report("busy");
	reporter.report("idle");
	fake.calls[2].finish(ok);
	await reporter.flushed();
	expect(fake.calls.map((c) => c.activity)).toEqual(["idle", "busy", "idle"]);
});

test("a failed activity call is swallowed and retried by the next request; an older babysit stops the reporter", async () => {
	const fake = fakeWriter();
	const reporter = createActivityReporter(fake.write);

	reporter.report("busy");
	fake.calls[0].finish({ code: 1, stderr: "error: no such session" });
	await reporter.flushed();
	// Not retried on its own...
	await tick();
	expect(fake.calls.length).toBe(1);
	// ...but by the next request, even of the same state.
	reporter.report("busy");
	expect(fake.calls.length).toBe(2);
	fake.calls[1].finish(new Error("spawn failed"));
	await reporter.flushed();
	reporter.report("idle");
	fake.calls[2].finish(ok);
	await reporter.flushed();
	expect(fake.calls.map((c) => c.activity)).toEqual(["busy", "busy", "idle"]);

	// A babysit without the command: never asked again in this process.
	reporter.report("busy");
	reporter.report("idle");
	fake.calls[3].finish({ code: 2, stderr: "error: unrecognized subcommand 'activity'\n" });
	await reporter.flushed();
	reporter.report("busy");
	reporter.report("idle");
	await reporter.flushed();
	expect(fake.calls.length).toBe(4);
});

test("a pi under babysit reports idle at session start, busy at agent_start, and idle at agent_settled, aborted or not", () => {
	const result = runFakeScenario(`
const reports = async (count) => {
	for (let i = 0; i < 100 && (read().activity ?? []).length < count; i++) await new Promise((r) => setTimeout(r, 20));
	return (read().activity ?? []).map(({ host, args }) => [host, ...args]);
};
await startSession();
assert.deepEqual(await reports(1), [['local', 'activity', '-s', 'pi-test', 'idle']]);
await hooks.get('agent_start')({ type: 'agent_start' }, ctx);
assert.deepEqual((await reports(2)).at(-1), ['local', 'activity', '-s', 'pi-test', 'busy']);
await hooks.get('agent_settled')({ type: 'agent_settled', aborted: true }, ctx);
assert.deepEqual((await reports(3)).at(-1), ['local', 'activity', '-s', 'pi-test', 'idle']);
await hooks.get('agent_start')({ type: 'agent_start' }, ctx);
await reports(4);
await hooks.get('agent_settled')({ type: 'agent_settled' }, ctx);
assert.deepEqual((await reports(5)).map((r) => r.at(-1)), ['idle', 'busy', 'idle', 'busy', 'idle']);
// An older babysit without the command is not asked again.
set({ activityError: { code: 2, stderr: "error: unrecognized subcommand 'activity'" } });
await hooks.get('agent_start')({ type: 'agent_start' }, ctx);
await reports(6);
await hooks.get('agent_settled')({ type: 'agent_settled' }, ctx);
await hooks.get('agent_start')({ type: 'agent_start' }, ctx);
await new Promise((r) => setTimeout(r, 300));
assert.equal(read().activity.length, 6);
// Never in the call log other tests count.
assert(!read().calls.some((c) => c.args[0] === 'activity'));
`);
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});

test("a pi outside babysit reports no activity", () => {
	const result = runFakeScenario(`
await startSession();
await hooks.get('agent_start')({ type: 'agent_start' }, ctx);
await hooks.get('agent_settled')({ type: 'agent_settled' }, ctx);
await new Promise((r) => setTimeout(r, 300));
assert.equal(read().activity, undefined);
`, {}, { env: { BABYSIT_SESSION_ID: undefined } });
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});
