import { expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";

// A worker that never finishes on its own must be told, through the real
// babysit poller, that most of its absolute timeout has elapsed. The fake `pi`
// answers that steering by settling with the message it received.
test("the poller warns a busy subagent before its absolute timeout stops it", () => {
	const babysit = spawnSync(process.env.PI_BABYSIT_CLI ?? "babysit", ["--version"], { encoding: "utf8" });
	if (babysit.status !== 0) throw new Error("babysit is required for this test");
	const dir = mkdtempSync(path.join(tmpdir(), "pi-babysit-time-limit-"));
	const fakePi = path.join(dir, "fake-pi.mjs");
	writeFileSync(
		fakePi,
		`#!/usr/bin/env node
import readline from 'node:readline';
const emit = (event) => process.stdout.write(JSON.stringify(event) + '\\n');
emit({ type: 'session' });
const rl = readline.createInterface({ input: process.stdin });
let task = '';
rl.on('line', (line) => {
  const command = JSON.parse(line);
  if (command.type === 'get_state') { emit({ type: 'response', command: 'get_state', success: true, data: { model: { id: 'fake-model' }, isStreaming: false } }); return; }
  if (command.type === 'prompt') {
    task = command.message;
    emit({ type: 'response', command: 'prompt', success: true });
    emit({ type: 'agent_start' });
    emit({ type: 'turn_start' });
    return;
  }
  if (command.type === 'steer') {
    emit({ type: 'response', command: 'steer', success: true });
    const text = 'steered: ' + command.message + ' | task note: ' + task.split('\\n\\n').at(-1);
    emit({ type: 'message_end', message: { role: 'assistant', content: [{ type: 'text', text }], usage: { input: 1, output: 1, totalTokens: 2, cost: { total: 0 } } } });
    emit({ type: 'agent_end', messages: [] });
    emit({ type: 'agent_settled' });
  }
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
extension({ registerTool: (t) => tools.set(t.name, t), on: (n, h) => hooks.set(n, h), registerMessageRenderer() {}, registerCommand() {}, getActiveTools: () => [], getThinkingLevel: () => 'low', sendMessage() {} });
const ctx = { hasUI: true, mode: 'tui', cwd: ${JSON.stringify(dir)}, ui: { setWidget() {}, notify() {}, theme: { fg: (_, s) => s, bg: (_, s) => s, bold: (s) => s } }, sessionManager: { getSessionId: () => 'time-limit', getSessionFile: () => undefined } };
await hooks.get('session_start')?.({}, ctx);
const call = (name, params) => tools.get(name).execute('t', { description: 'Exercise the subagent time limit', ...params }, undefined, undefined, ctx);
const started = await call('babysit_run', { profile: 'subagent', name: 'slow', task: 'Work until told otherwise', timeout: '8s', reapAfter: 'none' });
assert(!started.isError, JSON.stringify(started.content));
const startedAt = Date.now();
const waited = await call('babysit_wait', { id: 'slow', timeout: '7s' });
assert(!waited.isError, JSON.stringify(waited.content));
const text = waited.content[0].text;
assert(text.includes('steered: Time check: about '), text);
assert(text.includes('task note: Time limit: this worker is stopped at '), text);
// 80% of 8s: the warning is sent once about 6.4s after launch, before the stop.
const elapsed = Date.now() - startedAt;
assert(elapsed > 5_000 && elapsed < 8_000, String(elapsed));
await call('babysit_kill', { id: 'slow' });
await hooks.get('session_shutdown')?.({ reason: 'quit' });
console.log('ok');
process.exit(0);
`,
	);
	try {
		const result = spawnSync(process.execPath, [script], {
			cwd: import.meta.dir,
			env: { ...process.env, PI_BABYSIT_BIN: fakePi, PI_BABYSIT_DIR: path.join(dir, "root"), PI_BABYSIT_VIEW_CMD: "" },
			encoding: "utf8",
			timeout: 30_000,
		});
		expect(result.status, result.stdout + result.stderr).toBe(0);
		expect(result.stdout).toContain("ok");
	} finally {
		const env: NodeJS.ProcessEnv = { ...process.env };
		delete env.BABYSIT_DIR;
		spawnSync(process.env.PI_BABYSIT_CLI ?? "babysit", ["kill", "--namespace", "pi/time-limit"], {
			env, encoding: "utf8", timeout: 5_000,
		});
		rmSync(dir, { recursive: true, force: true });
	}
}, 40_000);
