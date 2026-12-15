import { expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";

// Someone else (the user in babysit-app, another pi) writes to an agent started here
// after its task settled: a prompt that starts a run, and a command that fails.
// Through the real babysit CLI with a fake RPC `pi`: the starter's next message
// joins that run as steering, and its wait returns the answer to that message,
// not the settled task's answer, and not the other client's failure.
test("the starter's next message to its agent after someone else's input gets its own answer", () => {
	const babysit = spawnSync(process.env.PI_BABYSIT_CLI ?? "babysit", ["--version"], { encoding: "utf8" });
	if (babysit.status !== 0) throw new Error("babysit is required for this test");
	const dir = mkdtempSync(path.join(tmpdir(), "pi-babysit-subagent-outside-"));
	const fakePi = path.join(dir, "fake-pi.mjs");
	writeFileSync(
		fakePi,
		`#!/usr/bin/env node
import readline from 'node:readline';
const emit = (event) => process.stdout.write(JSON.stringify(event) + '\\n');
const usage = { input: 1, output: 1, totalTokens: 2, cost: { total: 0 } };
const answer = (text) => emit({ type: 'message_end', message: { role: 'assistant', content: [{ type: 'text', text }], usage } });
let streaming = false;
let steered;
const run = (ms, text) => {
  streaming = true;
  emit({ type: 'agent_start' });
  emit({ type: 'turn_start' });
  setTimeout(() => {
    answer(steered ? 'steered: ' + steered : text);
    emit({ type: 'agent_end', messages: [] });
    emit({ type: 'agent_settled' });
    streaming = false;
  }, ms);
};
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const command = JSON.parse(line);
  const respond = (extra = {}) => emit({ id: command.id, type: 'response', command: command.type, success: true, ...extra });
  if (command.type === 'get_state') return respond({ data: { model: { id: 'fake-model' }, isStreaming: streaming } });
  if (command.type === 'get_session_stats') return respond({ data: {} });
  if (command.type === 'prompt') {
    respond();
    return run(command.message === 'outside' ? 1500 : 100, command.message === 'outside' ? 'outside answer' : 'first answer');
  }
  if (command.type === 'steer') { steered = command.message; return respond(); }
  emit({ id: command.id, type: 'response', command: command.type, success: false, error: 'unknown command' });
});
`,
		{ mode: 0o755 },
	);
	const script = path.join(dir, "scenario.ts");
	writeFileSync(
		script,
		`
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
const { default: extension } = await import(${JSON.stringify(path.join(import.meta.dir, "index.ts"))});
const tools = new Map(), hooks = new Map();
extension({ registerTool: (t) => tools.set(t.name, t), on: (n, h) => hooks.set(n, h), getActiveTools: () => [], getThinkingLevel: () => 'low', sendMessage() {} });
const ctx = { hasUI: true, mode: 'tui', cwd: ${JSON.stringify(dir)}, ui: { setStatus() {}, setWidget() {}, notify() {}, theme: { fg: (_, s) => s, bg: (_, s) => s, bold: (s) => s } }, sessionManager: { getSessionId: () => 'subagent-outside', getSessionFile: () => undefined } };
await hooks.get('session_start')?.({}, ctx);
const call = (name, params) => tools.get(name).execute('t', { description: 'Exercise outside input', ...params }, undefined, undefined, ctx);
const started = await call('babysit_run', { profile: 'subagent', name: 'worker', task: 'first', foreground: true, timeout: '60s', reapAfter: 'none' });
assert(!started.isError, JSON.stringify(started.content));
assert(started.content[0].text.endsWith('first answer'), started.content[0].text);
// Write to the worker as another client would, with ids of its own.
const checked = await call('babysit_check', { id: 'worker' });
const bsId = /log -s '([^']+)'/.exec(checked.details.logPath ?? '')?.[1];
assert(bsId, JSON.stringify(checked.details));
const shellEnv = { ...process.env }; delete shellEnv.BABYSIT_DIR;
for (const cmd of [{ id: 'app-1', type: 'prompt', message: 'outside' }, { id: 'app-2', type: 'bogus' }]) {
  const sent = spawnSync(process.env.PI_BABYSIT_CLI ?? 'babysit', ['send', '-s', bsId, '--', JSON.stringify(cmd)], { encoding: 'utf8', env: shellEnv });
  assert.equal(sent.status, 0, sent.stderr);
}
await new Promise((resolve) => setTimeout(resolve, 500));
const sent = await call('babysit_send', { id: 'worker', text: 'owner follow-up' });
assert(!sent.isError, JSON.stringify(sent.content));
assert.equal(sent.details.mode, 'steer', 'the outside run is streaming');
const waited = await call('babysit_wait', { id: 'worker', timeout: '30s' });
assert(!waited.isError, JSON.stringify(waited.content));
const text = waited.content[0].text;
// The steering carries the sender line, like every message.
assert(text.includes('steered: Message from agent "pi-outside-test"') && text.includes('owner follow-up'), text);
assert(!/first answer|Extension error|unknown command/.test(text), text);
assert(!(await call('babysit_kill', { id: 'worker' })).isError);
await hooks.get('session_shutdown')?.({ reason: 'quit' });
console.log('ok');
process.exit(0);
`,
	);
	try {
		const result = spawnSync(process.execPath, [script], {
			cwd: import.meta.dir,
			// This pi runs as a babysit session, so the worker is started here.
env: { ...process.env, BABYSIT_SESSION_ID: "pi-outside-test", PI_BABYSIT_BIN: fakePi, PI_BABYSIT_DIR: path.join(dir, "root") },
			encoding: "utf8",
			timeout: 90_000,
		});
		expect(result.status, result.stdout + result.stderr).toBe(0);
		expect(result.stdout).toContain("ok");
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}, 120_000);
