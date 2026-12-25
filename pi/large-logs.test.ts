import { expect, test } from "bun:test";
import { readLogChunks, taskSliceParser, parseTaskSlice } from "./index.ts";
import { runFakeScenario } from "./test-support/fake-babysit.ts";

// A subagent's RPC log can reach gigabytes. Reading it in one `babysit log`
// made pi append it to one JavaScript string, which threw "Invalid string
// length" inside a stream callback and ended pi. These tests pin the bounded
// reads that replaced it.

/** babysit `log --since S --until U --json` over `log`: output ends after the first LF at index >= U - 1. */
function fakeRead(log: Buffer, calls: Array<{ since: number; until?: number }>) {
	return async (_id: string, since: number, opts: { until?: number } = {}) => {
		calls.push({ since, until: opts.until });
		let end = log.length;
		if (opts.until !== undefined) {
			const lf = log.indexOf(10, Math.max(0, opts.until - 1));
			end = opts.until <= since ? since : lf < 0 ? log.length : lf + 1;
		}
		return { bytes: Buffer.from(log.subarray(since, end)), end, done: true };
	};
}

const log = Buffer.from(["short", "a line much longer than one chunk of ten bytes", "x", "", "tail without LF"].join("\n"));

test("a log is read in bounded ranges that end at line ends, and nothing is lost", async () => {
	const calls: Array<{ since: number; until?: number }> = [];
	const chunks: Array<{ text: string; start: number; end: number }> = [];
	const result = await readLogChunks("a", 0, {}, (bytes, start, end) => {
		chunks.push({ text: bytes.toString(), start, end });
	}, fakeRead(log, calls), 10);
	expect(chunks.map((c) => c.text).join("")).toBe(log.toString());
	for (const chunk of chunks.slice(0, -1)) expect(chunk.text.endsWith("\n")).toBe(true);
	for (let i = 1; i < chunks.length; i++) expect(chunks[i].start).toBe(chunks[i - 1].end);
	expect(result.end).toBe(log.length);
	// Every read is bounded.
	for (const call of calls) expect(call.until).toBe(call.since + 10);
});

test("a range read stops at its own end, and a scanner can resume before an incomplete line", async () => {
	const calls: Array<{ since: number; until?: number }> = [];
	let seen = "";
	await readLogChunks("a", 0, { until: 20 }, (bytes) => {
		seen += bytes.toString();
	}, fakeRead(log, calls), 10);
	// Through the end of the line that holds byte 19, and not further.
	expect(seen).toBe("short\na line much longer than one chunk of ten bytes\n");

	// A scanner that keeps the incomplete last line asks for it again only
	// while it moves forward; then the read ends.
	const resumed: number[] = [];
	const result = await readLogChunks("a", 0, {}, (bytes, start) => {
		resumed.push(start);
		const text = bytes.toString();
		const lastLf = text.lastIndexOf("\n");
		return lastLf < 0 ? start : start + lastLf + 1;
	}, fakeRead(log, []), 10);
	expect(new Set(resumed).size).toBe(resumed.length);
	expect(result.end).toBe(log.length);
});

test("a task slice parsed in pieces equals the slice parsed at once", () => {
	const ev = (event: unknown) => `${JSON.stringify(event)}\n`;
	const slice = Buffer.from([
		ev({ type: "agent_start" }),
		ev({ type: "message_end", message: { role: "assistant", content: [{ type: "text", text: "Done — ü" }] } }),
		ev({ type: "agent_end", messages: [] }),
		ev({ type: "agent_settled" }),
	].join(""));
	const whole = parseTaskSlice(slice, 100);
	for (const size of [1, 3, 7, 64]) {
		const parser = taskSliceParser();
		for (let at = 0; at < slice.length; at += size) parser.feed(slice.subarray(at, at + size), 100 + at);
		const pieces = parser.finish();
		expect(pieces.settle).toEqual(whole.settle);
		expect(pieces.progress.finalText).toBe(whole.progress.finalText);
	}
});

const ev = (event: unknown) => `${JSON.stringify(event)}\n`;
const task = [
	ev({ id: "p1", type: "response", command: "prompt", success: true, data: { disposition: "started" } }),
	ev({ type: "agent_start" }),
	ev({ type: "message_end", message: { role: "user", content: "Review" } }),
	ev({ type: "tool_execution_end", toolName: "babysit_run", result: { content: [{ type: "text", text: "x".repeat(2000) }] } }),
	ev({ type: "message_end", message: { role: "assistant", content: [{ type: "text", text: "Reviewed." }] } }),
	ev({ type: "agent_end", messages: [] }),
	ev({ type: "agent_settled" }),
].join("");
const peer = { id: "peer", state: "running", alive: true, parent: "someone-else", cmd: ["pi", "--mode", "rpc"] };

test("checking an agent reads its log in bounded ranges and still finds its answer", () => {
	const result = runFakeScenario(`
await startSession();
const checked = await call('check', { id: 'peer', host: 'local' });
assert(!checked.isError, text(checked));
assert.match(text(checked), /Reviewed\\./);
const reads = read().calls.filter((c) => c.args[0] === 'log' && c.args.includes('--json') && !c.args.includes('--timestamps'));
assert(reads.length > 3, 'expected several bounded reads: ' + reads.length);
for (const r of reads) assert(r.args.includes('--until'), 'unbounded log read: ' + r.args.join(' '));
`, { sessions: { local: { peer } }, logs: { peer: task } }, { env: { PI_BABYSIT_LOG_CHUNK_BYTES: "256" } });
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});

test("CLI output past the memory cap is an error result, not a pi crash", () => {
	const result = runFakeScenario(`
await startSession();
const checked = await call('check', { id: 'peer', host: 'local' });
assert.doesNotMatch(text(checked), /Reviewed\\./);
`, { sessions: { local: { peer } }, logs: { peer: task } }, { env: { PI_BABYSIT_CLI_STREAM_MAX_CHARS: "500" } });
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});
