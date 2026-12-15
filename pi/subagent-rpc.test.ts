import { expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";

// Drives a subagent end to end through the real babysit CLI with a fake RPC
// `pi`: launch through the TTY wrapper, a task far beyond the PTY canonical
// line limit delivered inline, progress streamed by `babysit log --follow`,
// a follow-up task, and the self-reaper marker and the limits the worker
// enforces itself in its environment.
test("subagents get long tasks inline and report streamed progress through babysit", () => {
	const babysit = spawnSync(process.env.PI_BABYSIT_CLI ?? "babysit", ["--version"], { encoding: "utf8" });
	if (babysit.status !== 0) throw new Error("babysit is required for this test");
	const dir = mkdtempSync(path.join(tmpdir(), "pi-babysit-subagent-rpc-"));
	const fakePi = path.join(dir, "fake-pi.mjs");
	writeFileSync(
		fakePi,
		`#!/usr/bin/env node
import readline from 'node:readline';
const emit = (event) => process.stdout.write(JSON.stringify(event) + '\\n');
emit({ type: 'session', argv: process.argv.slice(2), subagent: process.env.PI_BABYSIT_SUBAGENT ?? null, cwd: process.cwd(), limits: { timeout: process.env.PI_BABYSIT_TIMEOUT ?? null, maxTurns: process.env.PI_BABYSIT_MAX_TURNS ?? null, maxCost: process.env.PI_BABYSIT_MAX_COST ?? null } });
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  let command;
  try { command = JSON.parse(line); } catch { emit({ type: 'error', message: 'unparsable input of ' + line.length + ' bytes' }); return; }
  if (command.type === 'get_state') { emit({ id: command.id, type: 'response', command: 'get_state', success: true, data: { model: { id: 'fake-model' }, isStreaming: false } }); return; }
  if (command.type !== 'prompt') return;
  emit({ id: command.id, type: 'response', command: 'prompt', success: true });
  setTimeout(() => {
    emit({ type: 'agent_start' });
    emit({ type: 'turn_start' });
    emit({ type: 'tool_execution_start', toolName: 'read', args: { path: 'x' } });
    const text = 'received ' + Buffer.byteLength(command.message) + ' bytes';
    emit({ type: 'message_end', message: { role: 'assistant', content: [{ type: 'text', text }], usage: { input: 1, output: 2, totalTokens: 3, cost: { total: 0.001 } } } });
    emit({ type: 'agent_end', messages: [] });
    emit({ type: 'agent_settled' });
  }, 300);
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
const ctx = { hasUI: true, mode: 'tui', cwd: ${JSON.stringify(dir)}, ui: { setStatus() {}, setWidget() {}, notify() {}, theme: { fg: (_, s) => s, bg: (_, s) => s, bold: (s) => s } }, sessionManager: { getSessionId: () => 'subagent-rpc', getSessionFile: () => undefined } };
await hooks.get('session_start')?.({}, ctx);
const call = (name, params) => tools.get(name).execute('t', { description: 'Exercise subagent RPC', ...params }, undefined, undefined, ctx);
const task = 'x'.repeat(50_000);
const started = await call('babysit_run', { profile: 'subagent', name: 'worker', task, foreground: true, timeout: '60s', reapAfter: 'none', maxTurns: 50 });
assert(!started.isError, JSON.stringify(started.content));
const text = started.content[0].text;
// The task arrives intact, followed by the worker's time-limit note.
const received = Number(/received (\\d+) bytes/.exec(text)?.[1]);
assert(received > task.length + 'Task: '.length, text);
const checked = await call('babysit_check', { id: 'worker' });
assert(!checked.isError, JSON.stringify(checked.content));
const logCommand = checked.details.logPath ?? '';
assert(/ log -s 'worker-[0-9a-f]{6}' --raw$/.test(logCommand), logCommand);
assert(checked.content[0].text.includes('read'), checked.content[0].text);
const sent = await call('babysit_send', { id: 'worker', text: 'y'.repeat(20_000), mode: 'task' });
assert(!sent.isError, JSON.stringify(sent.content));
const waited = await call('babysit_wait', { id: 'worker', timeout: '30s' });
assert(!waited.isError, JSON.stringify(waited.content));
assert(Number(/received (\\d+) bytes/.exec(waited.content[0].text)?.[1]) > 20_000, waited.content[0].text);
const { spawnSync } = await import('node:child_process');
// A human runs the copied command in a shell with the default babysit root.
const shellEnv = { ...process.env }; delete shellEnv.BABYSIT_DIR;
const raw = spawnSync('sh', ['-c', logCommand], { encoding: 'utf8', env: shellEnv }).stdout;
const session = JSON.parse(raw.split('\\n').find((line) => line.includes('"type":"session"')));
assert.equal(session.subagent, '1');
assert.deepEqual(session.limits, { timeout: '60000ms', maxTurns: '50', maxCost: null });
assert(!session.argv.includes('--extension'), JSON.stringify(session.argv));
assert(!raw.includes('unparsable'), 'every RPC line arrived whole');
assert(!(await call('babysit_kill', { id: 'worker' })).isError);
await hooks.get('session_shutdown')?.({ reason: 'quit' });
console.log('ok');
process.exit(0);
`,
	);
	try {
		const result = spawnSync(process.execPath, [script], {
			cwd: import.meta.dir,
			env: { ...process.env, PI_BABYSIT_BIN: fakePi, PI_BABYSIT_DIR: path.join(dir, "root"), PI_BABYSIT_INTERNAL_SUBAGENT_DEPTH: "0" },
			encoding: "utf8",
			timeout: 90_000,
		});
		expect(result.status, result.stdout + result.stderr).toBe(0);
		expect(result.stdout).toContain("ok");
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}, 120_000);
