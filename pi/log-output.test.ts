import { expect, test } from "bun:test";
import { runFakeScenario } from "./test-support/fake-babysit.ts";
import { rawLogExceedsInlineLimit } from "./index.ts";

test("CLI output is decoded across pipe chunks", () => {
	// bs() decoded every stdout chunk on its own, so a multibyte character
	// split between two chunks became U+FFFD replacement characters.
	const result = runFakeScenario(`
assert(!(await call('run', { name: 'jp', command: 'echo', continueAfterStart: true })).isError);
const babysitId = meta('jp').babysitId;
set({ logs: { [babysitId]: '\u65e5\u672c\u8a9e \u2014 \ud83d\ude00 done\\n' }, splitLogAt: 1 });
const checked = await call('check', { id: 'jp', lines: 5 });
assert(!checked.isError, text(checked));
assert(text(checked).includes('\u65e5\u672c\u8a9e \u2014 \ud83d\ude00 done'), JSON.stringify(text(checked)));
assert(!text(checked).includes('\\ufffd'), JSON.stringify(text(checked)));
`);
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});

test("a completion does not stream a log far larger than the inline limit", () => {
	// The complete log was read (and for a live worker sent as one JSON string)
	// only to find that it does not fit, for every wait and notification.
	const result = runFakeScenario(`
assert(!(await call('run', { name: 'huge', command: 'build', continueAfterStart: true })).isError);
const babysitId = meta('huge').babysitId;
const state = read(); state.sessions.local[babysitId].output_bytes = 5_000_000_000; state.waitExit = { [babysitId]: 0 }; set(state);
const logsBefore = read().calls.filter((c) => c.args[0] === 'log').length;
const waited = await call('wait', { id: 'huge' });
assert(!waited.isError, text(waited));
assert.match(text(waited), /Output omitted \\(exceeds inline limit 8000 bytes\\)/);
assert.equal(read().calls.filter((c) => c.args[0] === 'log').length, logsBefore, 'the log was read');

// A small log is still inlined in full.
assert(!(await call('run', { name: 'small', command: 'build', continueAfterStart: true })).isError);
const small = meta('small').babysitId;
const next = read(); next.sessions.local[small].output_bytes = 20; next.waitExit = { [small]: 0 }; set(next);
assert.match(text(await call('wait', { id: 'small' })), /Output:\\noutput of /);
`);
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
	expect(rawLogExceedsInlineLimit(undefined, 8_000)).toBe(false);
	expect(rawLogExceedsInlineLimit(1_048_576, 8_000)).toBe(false);
	expect(rawLogExceedsInlineLimit(1_048_577, 2_000)).toBe(true);
	expect(rawLogExceedsInlineLimit(1_048_577, 24_000)).toBe(false);
});
