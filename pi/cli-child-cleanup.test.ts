import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { runFakeScenario } from "./test-support/fake-babysit";

// The extension starts babysit CLI calls in their own process group, so the
// OS does not end them with pi. A call still running when pi's process exits
// must be terminated by the extension, not left behind.
test("CLI calls still running when the process exits are terminated", () => {
	const result = runFakeScenario(`
const started = await call('run', { name: 'p', command: 'true', continueAfterStart: true });
assert(!started.isError, JSON.stringify(started));
set({ logDelayMs: 60000 });
void call('check', { id: 'p' });
const deadline = Date.now() + 5000;
while (!read().calls.some((c) => c.args[0] === 'log') && Date.now() < deadline) await new Promise((r) => setTimeout(r, 20));
assert(read().calls.some((c) => c.args[0] === 'log'), 'the check never started its log read');
console.log('FAKE=' + process.env.PI_BABYSIT_CLI);
`, {}, { env: { FAKE_NO_PARENT_GUARD: "1" } });
	expect(result.status, result.stdout + result.stderr).toBe(0);
	const fake = /FAKE=(\S+)/.exec(result.stdout)?.[1];
	expect(fake).toBeTruthy();
	const alive = spawnSync("pgrep", ["-f", `${fake} log`], { encoding: "utf8" }).stdout.trim();
	if (alive) spawnSync("pkill", ["-f", `${fake} log`]);
	expect(alive).toBe("");
});
