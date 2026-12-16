import { expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";
import {
	buildSubagentDoneResult,
	expectMatchOffset,
	parseEvents,
	parseRpcResponseBytes,
	STARTUP_PROBE_PATTERN,
	STARTUP_RETRY_PROBE_PATTERN,
	startupVerdict,
} from "./index.ts";
import { runFakeScenario } from "./test-support/fake-babysit.ts";

const ev = (event: unknown) => `${JSON.stringify(event)}\n`;

test("a response is found behind skip markers, at its exact log offset", () => {
	const marker = "\x1b_babysit-skip:5000\x1b\\\n";
	const response = ev({ id: "r1", type: "response", command: "steer", success: true });
	const bytes = Buffer.from(marker + ev({ type: "agent_start" }) + response + marker);
	const parsed = parseRpcResponseBytes(bytes, 100, "steer", "r1");
	expect(parsed).toEqual({ ok: true, data: undefined, offset: 100 + 5000 + Buffer.byteLength(ev({ type: "agent_start" }) + response) });
	expect(parseRpcResponseBytes(bytes, 100, "steer", "other")).toEqual({ ok: false, error: "no steer response found in log" });
});

test("expect --json offsets bound a read only when they lie past its start", () => {
	expect(expectMatchOffset('{"matched":"x","offset":500}', 100)).toBe(500);
	expect(expectMatchOffset('{"matched":"x","offset":100}', 100)).toBeUndefined();
	expect(expectMatchOffset('{"matched":"x"}', 100)).toBeUndefined();
	expect(expectMatchOffset("x", 100)).toBeUndefined();
});

test("the startup probe ends at the first model call, not at the user's own message", () => {
	// babysit's regex syntax; JavaScript reads these constructs the same way.
	const probe = new RegExp(STARTUP_PROBE_PATTERN.slice("(?m)".length), "m");
	const user = ev({ type: "message_end", message: { role: "user", content: 'say "role":"assistant"' } });
	expect(probe.test(ev({ type: "agent_start" }) + user)).toBe(false);
	expect(probe.test(user + ev({ type: "message_end", message: { role: "assistant", content: [], stopReason: "error" } }))).toBe(true);
	for (const type of ["error", "extension_error", "agent_settled"]) expect(probe.test(user + ev({ type }))).toBe(true);
	// Only a complete line.
	expect(probe.test(JSON.stringify({ type: "agent_settled" }))).toBe(false);
});

// pi-ai's failed request: stopReason error with an all-zero usage.
const zeroUsage = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } };
const failedCall = (errorMessage: string) =>
	ev({ type: "message_end", message: { role: "assistant", content: [], stopReason: "error", errorMessage, usage: zeroUsage } });
const answer = (text: string) =>
	ev({ type: "message_end", message: { role: "assistant", content: [{ type: "text", text }], stopReason: "stop", usage: { input: 1, output: 2, totalTokens: 3 } } });

test("a failed model call is no model response, and a retried one is not the outcome", () => {
	const failed = parseEvents(failedCall("HTTP 401"));
	expect(failed.modelCalls).toBe(0);
	expect(failed.errorMsg).toBe("HTTP 401");
	const retried = parseEvents(
		failedCall("529 overloaded") + ev({ type: "agent_end", messages: [], willRetry: true }) + ev({ type: "auto_retry_start", attempt: 1 }) + answer("fine"),
	);
	expect(retried.modelCalls).toBe(1);
	expect(retried.tokens).toBe(3);
	expect(retried.errorMsg).toBeUndefined();
	// A retry that fails too reports its own error.
	expect(parseEvents(failedCall("529") + ev({ type: "auto_retry_start", attempt: 1 }) + failedCall("529 again")).errorMsg).toBe("529 again");
	// Other errors are kept across a retry.
	expect(parseEvents(ev({ type: "extension_error", error: "boom" }) + ev({ type: "auto_retry_start", attempt: 1 })).errorMsg).toBe("boom");
	// A retry that pi cancels ends the task with the error it was retrying, not
	// as a success without an answer: RPC `abort_retry` (the run then settles)…
	const retrying =
		ev({ type: "agent_start" }) +
		failedCall("529 overloaded") +
		ev({ type: "agent_end", messages: [], willRetry: true }) +
		ev({ type: "auto_retry_start", attempt: 1 }) +
		ev({ type: "auto_retry_end", success: false, attempt: 1, finalError: "Retry cancelled" });
	const cancelled = parseEvents(retrying + ev({ type: "agent_settled", aborted: false }));
	expect(cancelled.errorMsg).toBe("529 overloaded (Retry cancelled)");
	expect(cancelled.retriedErrorMsg).toBeUndefined();
	expect(cancelled.done).toBe(true);
	expect(buildSubagentDoneResult(cancelled)).toEqual({ ok: false, body: "Extension error: 529 overloaded (Retry cancelled)" });
	// …or an abort during the backoff, which interrupts the task with that error.
	const aborted = parseEvents(retrying + ev({ type: "agent_settled", aborted: true }));
	expect(aborted.done).toBe(false);
	expect(aborted.errorMsg).toBe("529 overloaded (Retry cancelled)");
	// The run that resumes the interrupted task decides its outcome.
	const resumed = parseEvents(
		retrying +
			ev({ type: "agent_settled", aborted: true }) +
			ev({ type: "agent_start" }) +
			answer("done after all") +
			ev({ type: "agent_end", messages: [] }) +
			ev({ type: "agent_settled", aborted: false }),
	);
	expect(resumed.done).toBe(true);
	expect(buildSubagentDoneResult(resumed)).toEqual({ ok: true, body: "done after all" });
	// Retries that ran out keep the last call's own error.
	expect(
		parseEvents(
			failedCall("529") +
				ev({ type: "auto_retry_start", attempt: 1 }) +
				failedCall("529 again") +
				ev({ type: "auto_retry_end", success: false, attempt: 1, finalError: "529 again" }),
		).errorMsg,
	).toBe("529 again");
	// A retry that succeeded leaves no error, and nothing kept to restore later.
	const recovered = parseEvents(
		failedCall("529") + ev({ type: "auto_retry_start", attempt: 1 }) + answer("fine") + ev({ type: "auto_retry_end", success: true, attempt: 1 }),
	);
	expect(recovered.errorMsg).toBeUndefined();
	expect(recovered.retriedErrorMsg).toBeUndefined();
});

test("the startup verdict fails only a first call that failed and is not retried", () => {
	const user = ev({ type: "message_end", message: { role: "user", content: "go" } });
	expect(startupVerdict(user + answer("hi"))).toEqual({ verdict: "ok" });
	expect(startupVerdict(user + failedCall("HTTP 401"))).toEqual({ verdict: "pending" });
	expect(startupVerdict(user + failedCall("HTTP 401") + ev({ type: "agent_end", messages: [] }) + ev({ type: "agent_settled" }))).toEqual({
		verdict: "failed",
		error: "HTTP 401",
	});
	expect(startupVerdict(user + failedCall("529") + ev({ type: "agent_end", messages: [] }) + ev({ type: "auto_retry_start", attempt: 1 }))).toEqual({ verdict: "ok" });
	expect(startupVerdict(user + ev({ type: "error", message: "bad" }))).toEqual({ verdict: "failed", error: "bad" });
	const retryProbe = new RegExp(STARTUP_RETRY_PROBE_PATTERN.slice("(?m)".length), "m");
	expect(retryProbe.test(ev({ type: "agent_end", messages: [] }))).toBe(false);
	for (const type of ["auto_retry_start", "agent_settled", "error", "extension_error"]) expect(retryProbe.test(ev({ type }))).toBe(true);
});

test("responses followed by more than 1 MB of streaming output are found (launch and steering)", () => {
	// Every response is already followed by 1.5 MB in the log when it is read;
	// keeping only the newest 1 MB lost it: the launch killed an agent that had
	// accepted its task, and accepted steering was reported as rejected.
	const update = ev({ type: "message_update", assistantMessageEvent: { type: "text_delta", delta: "x".repeat(50_000) } });
	const result = runFakeScenario(`
await startSession();
const started = await call('run', { profile: 'subagent', name: 'flood', task: 'Stream', timeout: '60s', reapAfter: 'none' });
assert(!started.isError, text(started));
const steered = await call('send', { id: 'flood', text: 'More', mode: 'steer' });
assert(!steered.isError, text(steered));
assert.match(text(steered), /Steering queued/);
// Each read is bounded by the offset expect reported, with the bulky lines as markers.
const reads = read().calls.filter((c) => c.args[0] === 'log' && c.args.includes('--until') && c.args.includes('type=message_update'));
assert(reads.length >= 3, JSON.stringify(read().calls.filter((c) => c.args[0] === 'log')));
`, { rpcTrailer: update.repeat(30) });
	expect(result.status, result.stdout + result.stderr).toBe(0);
	expect(result.stdout).toContain("scenario passed");
});

// Through the real babysit CLI with a fake RPC `pi`: the same reads against
// babysit's own `expect --json`, `log --until` and `--skip-json` (the old
// window often passed here too, because the burst is still being logged when
// it is read), and a provider error that arrives after the user's own
// message_end.
test("RPC responses are read from the front of the range, and the startup probe waits for the model", () => {
	const babysit = spawnSync(process.env.PI_BABYSIT_CLI ?? "babysit", ["--version"], { encoding: "utf8" });
	if (babysit.status !== 0) throw new Error("babysit is required for this test");
	const dir = mkdtempSync(path.join(tmpdir(), "pi-babysit-rpc-response-"));
	const fakePi = path.join(dir, "fake-pi.mjs");
	writeFileSync(
		fakePi,
		`#!/usr/bin/env node
import readline from 'node:readline';
const emit = (event) => process.stdout.write(JSON.stringify(event) + '\\n');
// About 1.5 MB of streaming updates in one burst, right after a response.
const flood = () => {
  const delta = 'x'.repeat(50_000);
  let text = '';
  for (let i = 0; i < 30; i++) text += JSON.stringify({ type: 'message_update', assistantMessageEvent: { type: 'text_delta', delta } }) + '\\n';
  process.stdout.write(text);
};
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const command = JSON.parse(line);
  if (command.type === 'get_state') { emit({ id: command.id, type: 'response', command: 'get_state', success: true, data: { model: { id: 'fake-model' }, isStreaming: false } }); return; }
  if (command.type === 'steer') { emit({ id: command.id, type: 'response', command: 'steer', success: true }); flood(); return; }
  if (command.type !== 'prompt') return;
  emit({ id: command.id, type: 'response', command: 'prompt', success: true });
  emit({ type: 'agent_start' });
  emit({ type: 'message_end', message: { role: 'user', content: [{ type: 'text', text: command.message }] } });
  // pi-ai's failed request: an assistant message with stopReason error and
  // an all-zero usage, followed by pi's agent_end (and auto_retry_start when
  // it retries).
  const failure = (errorMessage) => ({ type: 'message_end', message: { role: 'assistant', content: [], stopReason: 'error', errorMessage, usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } } } });
  if (command.message.includes('AUTH-FAIL')) {
    setTimeout(() => {
      emit(failure('HTTP 401: invalid x-api-key'));
      emit({ type: 'turn_end' });
      emit({ type: 'agent_end', messages: [], willRetry: false });
      emit({ type: 'agent_settled' });
    }, 200);
    return;
  }
  if (command.message.includes('OVERLOADED')) {
    setTimeout(() => {
      emit(failure('529 overloaded_error'));
      emit({ type: 'turn_end' });
      emit({ type: 'agent_end', messages: [], willRetry: true });
      emit({ type: 'auto_retry_start', attempt: 1, maxAttempts: 3, delayMs: 300, errorMessage: '529 overloaded_error' });
      setTimeout(() => {
        emit({ type: 'agent_start' });
        emit({ type: 'message_end', message: { role: 'assistant', content: [{ type: 'text', text: 'retried fine' }], stopReason: 'stop', usage: { input: 1, output: 2, totalTokens: 3, cost: { total: 0.001 } } } });
        emit({ type: 'auto_retry_end', success: true, attempt: 1 });
        emit({ type: 'agent_end', messages: [] });
        emit({ type: 'agent_settled' });
      }, 300);
    }, 200);
    return;
  }
  flood();
  emit({ type: 'message_end', message: { role: 'assistant', content: [{ type: 'text', text: 'flooded' }], usage: { input: 1, output: 2, totalTokens: 3, cost: { total: 0.001 } } } });
  emit({ type: 'agent_end', messages: [] });
  emit({ type: 'agent_settled' });
});
`,
		{ mode: 0o755 },
	);
	const script = path.join(dir, "scenario.ts");
	writeFileSync(
		script,
		`
import assert from 'node:assert/strict';
const { default: extension } = await import(${JSON.stringify(path.join(import.meta.dir, "index.ts"))});
const tools = new Map(), hooks = new Map();
extension({ registerTool: (t) => tools.set(t.name, t), on: (n, h) => hooks.set(n, h), getActiveTools: () => [], getThinkingLevel: () => 'low', sendMessage() {} });
const ctx = { hasUI: true, mode: 'tui', cwd: ${JSON.stringify(dir)}, ui: { setStatus() {}, setWidget() {}, notify() {}, theme: { fg: (_, s) => s, bg: (_, s) => s, bold: (s) => s } }, sessionManager: { getSessionId: () => 'rpc-response', getSessionFile: () => undefined } };
await hooks.get('session_start')?.({}, ctx);
const call = (name, params) => tools.get(name).execute('t', { description: 'Exercise RPC responses', ...params }, undefined, undefined, ctx);
const text = (result) => result.content.map((part) => part.text ?? '').join('');
try {
	// The prompt response is followed by 1.5 MB of streaming output.
	const started = await call('babysit_run', { profile: 'subagent', name: 'flood', task: 'Stream a lot', timeout: '60s', reapAfter: 'none' });
	assert(!started.isError, text(started));
	const answered = await call('babysit_wait', { id: 'flood', timeout: '30s' });
	assert.match(text(answered), /flooded/);
	// Steering accepted while the agent streams again.
	const steered = await call('babysit_send', { id: 'flood', text: 'More', mode: 'steer' });
	assert(!steered.isError, text(steered));
	assert.match(text(steered), /Steering queued|queued as steering|sent to/);

	// A provider error 200 ms after the user's own message_end fails the launch.
	const failed = await call('babysit_run', { profile: 'subagent', name: 'auth', task: 'AUTH-FAIL', timeout: '60s', reapAfter: 'none' });
	assert(failed.isError, text(failed));
	assert.match(text(failed), /failed before its first model response: HTTP 401: invalid x-api-key/);

	// A retryable error that pi retries does not fail the launch.
	const retried = await call('babysit_run', { profile: 'subagent', name: 'retry', task: 'OVERLOADED', timeout: '60s', reapAfter: 'none' });
	assert(!retried.isError, text(retried));
	const retriedAnswer = await call('babysit_wait', { id: 'retry', timeout: '30s' });
	assert.match(text(retriedAnswer), /retried fine/);
	assert.doesNotMatch(text(retriedAnswer), /Extension error|overloaded/);
} finally {
	await call('babysit_kill', { id: 'flood' }).catch(() => {});
	await call('babysit_kill', { id: 'auth' }).catch(() => {});
	await call('babysit_kill', { id: 'retry' }).catch(() => {});
	await hooks.get('session_shutdown')?.({ reason: 'quit' });
}
console.log('ok');
process.exit(0);
`,
	);
	try {
		const result = spawnSync(process.execPath, [script], {
			cwd: import.meta.dir,
			env: { ...process.env, PI_BABYSIT_BIN: fakePi, PI_BABYSIT_DIR: path.join(dir, "root") },
			encoding: "utf8",
			timeout: 90_000,
		});
		expect(result.status, result.stdout + result.stderr).toBe(0);
		expect(result.stdout).toContain("ok");
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}, 120_000);
