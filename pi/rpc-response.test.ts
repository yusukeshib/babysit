import { expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { expectMatchOffset, parseRpcResponseBytes, STARTUP_PROBE_PATTERN } from "./index.ts";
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
  if (command.message.includes('AUTH-FAIL')) {
    setTimeout(() => {
      emit({ type: 'message_end', message: { role: 'assistant', content: [], stopReason: 'error', errorMessage: 'HTTP 401: invalid x-api-key' } });
      emit({ type: 'agent_end', messages: [] });
      emit({ type: 'agent_settled' });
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
} finally {
	await call('babysit_kill', { id: 'flood' }).catch(() => {});
	await call('babysit_kill', { id: 'auth' }).catch(() => {});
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
