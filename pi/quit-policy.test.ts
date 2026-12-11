import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { parseQuitPolicy, terminatedOnQuit } from "./index.ts";

test("PI_BABYSIT_ON_QUIT defaults to keep and warns about unknown values", () => {
	expect(parseQuitPolicy(undefined)).toEqual({ policy: "keep" });
	expect(parseQuitPolicy("")).toEqual({ policy: "keep" });
	expect(parseQuitPolicy(" Keep ")).toEqual({ policy: "keep" });
	expect(parseQuitPolicy("terminate")).toEqual({ policy: "terminate" });
	const invalid = parseQuitPolicy("kill");
	expect(invalid.policy).toBe("keep");
	expect(invalid.warning).toContain("PI_BABYSIT_ON_QUIT");
});

test("only workers that would never end are terminated on quit by default", () => {
	const bounded = { kind: "process" as const, timeoutMs: 60_000 };
	const unbounded = { kind: "process" as const };
	const agent = { kind: "subagent" as const, timeoutMs: 900_000, reapAfter: "120s" };
	const reapingAgent = { kind: "subagent" as const, reapAfter: "120s" };
	const boundedAgent = { kind: "subagent" as const, timeoutMs: 900_000, reapAfter: "none" };
	const endlessAgent = { kind: "subagent" as const, reapAfter: "off" };
	for (const meta of [bounded, agent, reapingAgent, boundedAgent]) {
		expect(terminatedOnQuit(meta, "keep")).toBe(false);
		expect(terminatedOnQuit(meta, "terminate")).toBe(true);
	}
	for (const meta of [unbounded, endlessAgent, { kind: "subagent" as const }, undefined]) {
		expect(terminatedOnQuit(meta, "keep")).toBe(true);
		expect(terminatedOnQuit(meta, "terminate")).toBe(true);
	}
});

// A fake local babysit registry records every kill, so the scenario proves
// which workers a real Pi quit terminates without touching ~/.babysit.
const FAKE_BABYSIT = `#!/usr/bin/env bun
import fs from 'node:fs';
const args = process.argv.slice(2); const file = process.env.FAKE_STATE;
const lock = file + '.lock'; for (;;) { try { fs.mkdirSync(lock); break; } catch { Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 5); } }
const state = JSON.parse(fs.readFileSync(file, 'utf8'));
state.calls.push(args);
const save = () => { fs.writeFileSync(file + '.tmp', JSON.stringify(state)); fs.renameSync(file + '.tmp', file); fs.rmdirSync(lock); };
const command = args[0]; const id = args[args.indexOf('-s') + 1];
if (command === 'events') {
  save();
  const emit = (value) => console.log(JSON.stringify(value));
  const snapshot = () => Object.values(JSON.parse(fs.readFileSync(file, 'utf8')).sessions);
  emit({ type: 'hello', protocol: 1 }); emit({ type: 'snapshot', sessions: snapshot() });
  const rl = (await import('node:readline')).createInterface({ input: process.stdin });
  rl.on('line', (line) => { for (const session of snapshot()) emit({ type: 'changed', session }); emit({ type: 'synced', sync: JSON.parse(line).sync }); });
  await new Promise((resolve) => rl.on('close', resolve)); process.exit(0);
}
if (command === '--version') console.log('babysit 0.16.0');
else if (command === 'run') { const rid = args[args.indexOf('--id') + 1]; state.sessions[rid] = { id: rid, state: 'running', alive: true }; console.log(JSON.stringify({ id: rid })); }
else if (command === 'kill') { if (!state.sessions[id]) { console.error('error: session not found: ' + id); save(); process.exit(1); } Object.assign(state.sessions[id], { state: 'killed', alive: false }); console.log(JSON.stringify({ killed: true, confirmed: true })); }
else if (command === 'wait') { save(); process.exit(124); }
else if (command === 'log') { if (args.includes('--json')) console.log(JSON.stringify({ text: '', offset: 0, done: false })); }
else { console.error('unexpected ' + args.join(' ')); save(); process.exit(1); }
save();
`;

function runQuitScenario(onQuit: string | undefined, expectedKilled: string[]) {
	const dir = mkdtempSync(path.join(tmpdir(), "pi-babysit-quit-"));
	const fake = path.join(dir, "babysit");
	writeFileSync(fake, FAKE_BABYSIT, { mode: 0o755 });
	const state = path.join(dir, "state.json");
	// A worker in this Pi session's namespace without pi-babysit metadata.
	writeFileSync(state, JSON.stringify({ sessions: { "manual-000000": { id: "manual-000000", state: "running", alive: true } }, calls: [] }));
	const script = path.join(dir, "scenario.ts");
	writeFileSync(
		script,
		`
import assert from 'node:assert/strict';
import fs from 'node:fs';
import extension from ${JSON.stringify(path.join(import.meta.dir, "index.ts"))};
const tools = new Map(), hooks = new Map();
extension({ registerTool: (t) => tools.set(t.name, t), on: (n, h) => hooks.set(n, h), registerCommand() {}, registerMessageRenderer() {}, getActiveTools: () => [], getThinkingLevel: () => 'low', sendMessage() {} });
const ctx = { hasUI: true, mode: 'tui', cwd: ${JSON.stringify(dir)}, isIdle: () => true, ui: { setWidget() {}, notify() {}, theme: { fg: (_, s) => s, bg: (_, s) => s, bold: (s) => s } }, sessionManager: { getSessionId: () => 'quit', getSessionFile: () => undefined } };
const read = () => JSON.parse(fs.readFileSync(process.env.FAKE_STATE, 'utf8'));
const metaDir = process.env.PI_BABYSIT_DIR + '/meta';
const meta = (id) => JSON.parse(fs.readFileSync(metaDir + '/' + id + '.json', 'utf8'));
const run = async (args) => { const result = await tools.get('babysit_run').execute('t', { description: 'Exercise quit policy', continueAfterStart: true, pty: false, command: 'sleep 600', ...args }, undefined, undefined, ctx); assert(!result.isError, JSON.stringify(result)); };
await run({ name: 'bounded', timeout: '10m' });
await run({ name: 'unbounded', timeout: 'none' });
assert.equal(meta('bounded').timeoutMs, 600000);
assert.equal(meta('unbounded').timeoutMs, undefined);
// Subagents are registered directly: the quit policy reads only their metadata.
const state = read();
for (const [name, extra] of [['agent', { reapAfter: '120s', timeoutMs: 900000, deadlineAt: Date.now() + 900000 }], ['endless-agent', { reapAfter: 'none' }]]) {
  const babysitId = name + '-000000';
  state.sessions[babysitId] = { id: babysitId, state: 'running', alive: true };
  fs.writeFileSync(metaDir + '/' + name + '.json', JSON.stringify({ kind: 'subagent', namespace: meta('bounded').namespace, babysitId, name, description: 'Agent ' + name, task: 'Work', notified: true, promptOffset: 0, ...extra }));
}
fs.writeFileSync(process.env.FAKE_STATE, JSON.stringify(state));
const kills = () => read().calls.filter((args) => args[0] === 'kill').map((args) => args[args.indexOf('-s') + 1]);
const errors = [];
const originalError = console.error;
console.error = (...args) => errors.push(args.join(' '));
try {
  for (const reason of ['reload', 'new', 'resume', 'fork']) await hooks.get('session_shutdown')({ reason });
  assert.deepEqual(kills(), [], 'only a real quit terminates workers');
  await hooks.get('session_shutdown')({ reason: 'quit' });
} finally { console.error = originalError; }
const idOf = (name) => name === 'manual' ? 'manual-000000' : (fs.existsSync(metaDir + '/' + name + '.json') ? meta(name).babysitId : name);
const expected = ${JSON.stringify(expectedKilled)}.map(idOf).sort();
assert.deepEqual([...new Set(kills())].sort(), expected);
const running = Object.values(read().sessions).filter((s) => s.state === 'running').map((s) => s.id).sort();
const all = ['bounded', 'unbounded', 'agent', 'endless-agent', 'manual'].map(idOf);
assert.deepEqual(running, all.filter((id) => !expected.includes(id)).sort());
const warnings = errors.filter((line) => line.includes('PI_BABYSIT_ON_QUIT'));
assert.equal(warnings.length, process.env.EXPECT_WARNING === '1' ? 1 : 0, JSON.stringify(errors));
console.log('quit scenario passed');
process.exit(0);
`,
	);
	try {
		const env: Record<string, string | undefined> = {
			...process.env,
			PI_BABYSIT_CLI: fake,
			PI_BABYSIT_DIR: path.join(dir, "root"),
			PI_BABYSIT_QUICK_GRACE: "1ms",
			PI_BABYSIT_RETENTION_DAYS: "0",
			FAKE_STATE: state,
			EXPECT_WARNING: onQuit === "bogus" ? "1" : "0",
		};
		delete env.PI_BABYSIT_ON_QUIT;
		if (onQuit !== undefined) env.PI_BABYSIT_ON_QUIT = onQuit;
		const result = spawnSync(process.execPath, [script], { cwd: import.meta.dir, env, encoding: "utf8", timeout: 30_000 });
		expect(result.status, result.stdout + result.stderr).toBe(0);
		expect(result.stdout).toContain("quit scenario passed");
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}

test("Pi quit keeps subagents and bounded processes and terminates unbounded work", () => {
	runQuitScenario(undefined, ["unbounded", "endless-agent", "manual"]);
}, 40_000);

test("an invalid PI_BABYSIT_ON_QUIT warns once and keeps the default", () => {
	runQuitScenario("bogus", ["unbounded", "endless-agent", "manual"]);
}, 40_000);

test("PI_BABYSIT_ON_QUIT=terminate terminates every worker on quit", () => {
	runQuitScenario("terminate", ["bounded", "unbounded", "agent", "endless-agent", "manual"]);
}, 40_000);
