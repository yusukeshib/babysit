import { expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { SUBAGENT_STATUS_REQUEST_ID, parseEvents, parseRpcResponseBytes, requestSubagentStatus } from "./index.ts";

const statusResponse = (command: string, extra: Record<string, unknown> = {}) =>
	JSON.stringify({ id: SUBAGENT_STATUS_REQUEST_ID, type: "response", command, success: true, ...extra });

test("status responses never become task progress, answers or errors", () => {
	const log = [
		statusResponse("get_session_stats", { data: { tokens: { total: 9 }, cost: 1 } }),
		JSON.stringify({ id: SUBAGENT_STATUS_REQUEST_ID, type: "response", command: "get_session_stats", success: false, error: "unknown command" }),
		statusResponse("get_state", { data: { isStreaming: true } }),
	].join("\n");
	const progress = parseEvents(log);
	expect(progress.errorMsg).toBeUndefined();
	expect(progress.finalText).toBe("");
	expect(progress.logText).toBe("");
});

test("pi-babysit's own get_state wait skips a status answer and other clients' answers", () => {
	const status = `${statusResponse("get_state", { data: { isStreaming: true } })}\n`;
	const app = `${JSON.stringify({ id: "app-1", type: "response", command: "get_state", success: true, data: { isStreaming: true } })}\n`;
	const own = `${JSON.stringify({ id: "rpc-1", type: "response", command: "get_state", success: true, data: { isStreaming: false } })}\n`;
	const others = parseRpcResponseBytes(Buffer.from(status + app), 10, "get_state", "rpc-1");
	expect(others).toEqual({ ok: false, error: "no get_state response found in log" });
	const all = parseRpcResponseBytes(Buffer.from(status + app + own), 10, "get_state", "rpc-1");
	expect(all).toEqual({ ok: true, data: { isStreaming: false }, offset: 10 + status.length + app.length + own.length });
});

test("a burst of triggers folds into one more request pair", async () => {
	const sent: string[] = [];
	let release!: () => void;
	const gate = new Promise<void>((resolve) => (release = resolve));
	const send = async (_id: string, cmd: Record<string, unknown>) => {
		expect(cmd.id).toBe(SUBAGENT_STATUS_REQUEST_ID);
		sent.push(String(cmd.type));
		if (sent.length === 1) await gate;
		return { offset: 0 };
	};
	const first = requestSubagentStatus("burst", send);
	void requestSubagentStatus("burst", send);
	void requestSubagentStatus("burst", send);
	release();
	await first;
	expect(sent).toEqual(["get_session_stats", "get_state", "get_session_stats", "get_state"]);
});

// End to end through the real babysit CLI with a fake RPC `pi` that records
// every command it receives next to markers for the events it emits.
test("subagents are asked for their status after start, each assistant message and settling, never on a timer", () => {
	const babysit = spawnSync(process.env.PI_BABYSIT_CLI ?? "babysit", ["--version"], { encoding: "utf8" });
	if (babysit.status !== 0) throw new Error("babysit is required for this test");
	const dir = mkdtempSync(path.join(tmpdir(), "pi-babysit-subagent-status-"));
	const received = path.join(dir, "received.jsonl");
	const fakePi = path.join(dir, "fake-pi.mjs");
	writeFileSync(
		fakePi,
		`#!/usr/bin/env node
import readline from 'node:readline';
import { appendFileSync } from 'node:fs';
const record = (entry) => appendFileSync(${JSON.stringify(received)}, JSON.stringify(entry) + '\\n');
const emit = (event) => { if (!event.type.startsWith('response')) record({ emitted: event.type }); process.stdout.write(JSON.stringify(event) + '\\n'); };
const respond = (id, command, data) => process.stdout.write(JSON.stringify({ id, type: 'response', command, success: true, data }) + '\\n');
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const command = JSON.parse(line);
  record({ received: command.type, id: command.id ?? null });
  if (command.type === 'get_state') return respond(command.id, 'get_state', { model: { id: 'fake-model' }, isStreaming: false, thinkingLevel: 'low' });
  if (command.type === 'get_session_stats') return respond(command.id, 'get_session_stats', { tokens: { total: 3 }, cost: 0.001 });
  if (command.type !== 'prompt') return;
  respond(command.id, 'prompt');
  setTimeout(() => {
    emit({ type: 'agent_start' });
    emit({ type: 'message_end', message: { role: 'assistant', content: [{ type: 'text', text: 'the answer' }], usage: { input: 1, output: 2, totalTokens: 3, cost: { total: 0.001 } } } });
  }, 1500);
  setTimeout(() => emit({ type: 'agent_end', messages: [] }), 2500);
  setTimeout(() => emit({ type: 'agent_settled' }), 3500);
});
`,
		{ mode: 0o755 },
	);
	const script = path.join(dir, "scenario.ts");
	writeFileSync(
		script,
		`
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
const { default: extension } = await import(${JSON.stringify(path.join(import.meta.dir, "index.ts"))});
const tools = new Map(), hooks = new Map();
extension({ registerTool: (t) => tools.set(t.name, t), on: (n, h) => hooks.set(n, h), getActiveTools: () => [], getThinkingLevel: () => 'low', sendMessage() {} });
const ctx = { hasUI: true, mode: 'tui', cwd: ${JSON.stringify(dir)}, ui: { setStatus() {}, setWidget() {}, notify() {}, theme: { fg: (_, s) => s, bg: (_, s) => s, bold: (s) => s } }, sessionManager: { getSessionId: () => 'subagent-status', getSessionFile: () => undefined } };
await hooks.get('session_start')?.({}, ctx);
const call = (name, params) => tools.get(name).execute('t', { description: 'Exercise subagent status', ...params }, undefined, undefined, ctx);
const done = await call('babysit_run', { profile: 'subagent', name: 'worker', task: 't', foreground: true, timeout: '60s', reapAfter: 'none' });
assert(!done.isError, JSON.stringify(done.content));
assert(done.content[0].text.endsWith('\\n\\nthe answer'), done.content[0].text);
assert(!/get_session_stats|pi-babysit-status|fake-model|Extension error/.test(done.content[0].text), done.content[0].text);
const checked = await call('babysit_check', { id: 'worker' });
assert(!checked.isError, JSON.stringify(checked.content));
assert(!/get_session_stats|pi-babysit-status|fake-model/.test(checked.content[0].text), checked.content[0].text);
await new Promise((resolve) => setTimeout(resolve, 2000));
const lines = () => readFileSync(${JSON.stringify(received)}, 'utf8').trim().split('\\n').map((line) => JSON.parse(line));
const seq = lines().map((e) => e.emitted ? 'emit:' + e.emitted : e.received + (e.id === 'pi-babysit-status' ? '#' + e.id : ''));
const pair = ['get_session_stats#pi-babysit-status', 'get_state#pi-babysit-status'];
const pairsBetween = (from, to) => { const part = seq.slice(from, to < 0 ? seq.length : to); let n = 0; for (let i = 0; i + 1 < part.length; i++) if (part[i] === pair[0] && part[i + 1] === pair[1]) n++; return n; };
const prompt = seq.indexOf('prompt'), message = seq.indexOf('emit:message_end'), settled = seq.indexOf('emit:agent_settled');
assert.deepEqual(seq.slice(0, 2), ['get_state', 'prompt'], seq.join(' '));
assert.equal(pairsBetween(prompt, message), 1, 'one pair right after start: ' + seq.join(' '));
assert.equal(pairsBetween(message, settled), 1, 'one pair after the assistant message: ' + seq.join(' '));
assert.equal(pairsBetween(settled, -1), 1, 'one pair after settling: ' + seq.join(' '));
// Nothing else, and nothing more while the worker sits idle.
assert.equal(seq.filter((s) => !s.startsWith('emit:')).length, 2 + 6, seq.join(' '));
const before = lines().length;
await new Promise((resolve) => setTimeout(resolve, 3000));
assert.equal(lines().length, before, 'no requests on a timer');
assert(!(await call('babysit_kill', { id: 'worker' })).isError);
await hooks.get('session_shutdown')?.({ reason: 'quit' });
console.log('ok');
process.exit(0);
`,
	);
	try {
		const result = spawnSync(process.execPath, [script], {
			cwd: import.meta.dir,
			// This pi runs as a babysit session: it asks the agents it started for their status.
env: { ...process.env, BABYSIT_SESSION_ID: "pi-status-test", PI_BABYSIT_BIN: fakePi, PI_BABYSIT_DIR: path.join(dir, "root") },
			encoding: "utf8",
			timeout: 90_000,
		});
		expect(result.status, result.stdout + result.stderr).toBe(0);
		expect(result.stdout).toContain("ok");
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}, 120_000);
