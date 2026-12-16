import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { sessionsStartedByOwnProcesses, terminatedOnQuit } from "./index.ts";

test("only processes started here without a timeout are terminated on quit; agents never", () => {
	const self = "pi-self";
	const here = { parent: self };
	const unbounded = { kind: "process" as const, ...here };
	for (const meta of [
		{ kind: "process" as const, timeoutMs: 60_000, ...here },
		{ kind: "subagent" as const, timeoutMs: 900_000, reapAfter: "120s", ...here },
		{ kind: "subagent" as const, reapAfter: "off", ...here },
		{ kind: "subagent" as const, ...here },
	]) {
		expect(terminatedOnQuit(meta, self)).toBe(false);
	}
	expect(terminatedOnQuit(unbounded, self)).toBe(true);
	// References are never terminated, however unbounded: another parent, none,
	// metadata from before parents were recorded, and every session when this
	// pi does not run under babysit.
	for (const parent of ["other-pi", null, undefined]) {
		expect(terminatedOnQuit({ kind: "process", parent }, self)).toBe(false);
	}
	expect(terminatedOnQuit(unbounded, undefined)).toBe(false);
});

test("untracked sessions are terminated on quit only when their parent chain reaches an own process", () => {
	const row = (id: string, parent: string | null, state = "running") => ({ id, parent, state });
	const registries = new Map([
		["local", [
			row("proc-1", "pi-self"),
			row("child", "proc-1"),
			row("grandchild", "child"),
			row("done-child", "proc-1", "exited"),
			row("agent-1", "pi-self"),
			row("agent-work", "agent-1"),
			{ ...row("moved", "proc-1"), cmd: ["/usr/bin/pi", "--mode=rpc"] },
			row("manual", null),
			row("other-pi-child", "other-pi"),
			row("loop-a", "loop-b"),
			row("loop-b", "loop-a"),
		]],
		// babysit forwards the parent to remote hosts.
		["ts://alpha", [row("remote-child", "child"), row("remote-proc", "pi-self"), row("remote-work", "moved")]],
	]);
	const found = sessionsStartedByOwnProcesses(registries, new Set(["proc-1", "remote-proc"]), new Set(["proc-1", "remote-proc", "agent-1"]));
	expect(found).toEqual([
		{ host: "local", id: "child" },
		{ host: "local", id: "grandchild" },
		{ host: "ts://alpha", id: "remote-child" },
	]);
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

function runQuitScenario(expectedKilled: string[]) {
	const dir = mkdtempSync(path.join(tmpdir(), "pi-babysit-quit-"));
	const fake = path.join(dir, "babysit");
	writeFileSync(fake, FAKE_BABYSIT, { mode: 0o755 });
	const state = path.join(dir, "state.json");
	// An untracked worker without a parent: not this Pi session's work.
	writeFileSync(state, JSON.stringify({ sessions: { "manual-000000": { id: "manual-000000", state: "running", alive: true, parent: null } }, calls: [] }));
	const script = path.join(dir, "scenario.ts");
	writeFileSync(
		script,
		`
import assert from 'node:assert/strict';
import fs from 'node:fs';
import extension from ${JSON.stringify(path.join(import.meta.dir, "index.ts"))};
const tools = new Map(), hooks = new Map();
extension({ registerTool: (t) => tools.set(t.name, t), on: (n, h) => hooks.set(n, h), getActiveTools: () => [], getThinkingLevel: () => 'low', sendMessage() {} });
const ctx = { hasUI: true, mode: 'tui', cwd: ${JSON.stringify(dir)}, isIdle: () => true, ui: { setStatus() {}, setWidget() {}, notify() {}, theme: { fg: (_, s) => s, bg: (_, s) => s, bold: (s) => s } }, sessionManager: { getSessionId: () => 'quit', getSessionFile: () => undefined } };
const read = () => JSON.parse(fs.readFileSync(process.env.FAKE_STATE, 'utf8'));
const metaDir = process.env.PI_BABYSIT_DIR + '/meta';
const meta = (id) => JSON.parse(fs.readFileSync(metaDir + '/' + id + '.json', 'utf8'));
const run = async (args) => { const result = await tools.get('babysit_run').execute('t', { description: 'Exercise quit behavior', continueAfterStart: true, pty: false, command: 'sleep 600', ...args }, undefined, undefined, ctx); assert(!result.isError, JSON.stringify(result)); };
await run({ name: 'bounded', timeout: '10m' });
await run({ name: 'unbounded', timeout: 'none' });
assert.equal(meta('bounded').timeoutMs, 600000);
assert.equal(meta('unbounded').timeoutMs, undefined);
assert.equal(meta('unbounded').parent, 'pi-self');
// Subagents are registered directly: the quit behavior reads only their metadata.
const state = read();
for (const [name, extra] of [['agent', { parent: 'pi-self', reapAfter: '120s', timeoutMs: 900000, deadlineAt: Date.now() + 900000 }], ['endless-agent', { parent: 'pi-self', reapAfter: 'none' }], ['top-level-agent', { parent: null }], ['foreign', { parent: 'other-pi' }], ['old-agent', { owner: 'self' }]]) {
  const babysitId = name + '-000000';
  state.sessions[babysitId] = { id: babysitId, state: 'running', alive: true };
  fs.writeFileSync(metaDir + '/' + name + '.json', JSON.stringify({ kind: 'subagent', babysitId, name, description: 'Agent ' + name, task: 'Work', notified: true, promptOffset: 0, ...extra }));
}
// Sessions started by the commands of a tracked process (by its child, too),
// and one started by a subagent's command, which the subagent cleans up itself.
state.sessions['child-000000'] = { id: 'child-000000', state: 'running', alive: true, parent: meta('bounded').babysitId };
state.sessions['grandchild-000000'] = { id: 'grandchild-000000', state: 'running', alive: true, parent: 'child-000000' };
state.sessions['agent-work-000000'] = { id: 'agent-work-000000', state: 'running', alive: true, parent: 'agent-000000' };
// An untracked agent moved under a process still owns its own work.
state.sessions['moved-000000'] = { id: 'moved-000000', state: 'running', alive: true, parent: meta('bounded').babysitId, cmd: ['pi', '--mode', 'rpc'] };
state.sessions['moved-work-000000'] = { id: 'moved-work-000000', state: 'running', alive: true, parent: 'moved-000000' };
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
const idOf = (name) => fs.existsSync(metaDir + '/' + name + '.json') ? meta(name).babysitId : name + '-000000';
const expected = ${JSON.stringify(expectedKilled)}.map(idOf).sort();
assert.deepEqual([...new Set(kills())].sort(), expected);
const running = Object.values(read().sessions).filter((s) => s.state === 'running').map((s) => s.id).sort();
const all = ['bounded', 'unbounded', 'agent', 'endless-agent', 'top-level-agent', 'foreign', 'old-agent', 'manual', 'child', 'grandchild', 'agent-work', 'moved', 'moved-work'].map(idOf);
assert.deepEqual(running, all.filter((id) => !expected.includes(id)).sort());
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
			// This pi runs as babysit session pi-self: what it starts records that parent.
			BABYSIT_SESSION_ID: "pi-self",
		};
		for (const name of ["PI_BABYSIT_SUBAGENT", "PI_BABYSIT_REAP_AFTER", "PI_BABYSIT_TIMEOUT", "BABYSIT_NAMESPACE"]) delete env[name];
		const result = spawnSync(process.execPath, [script], { cwd: import.meta.dir, env, encoding: "utf8", timeout: 30_000 });
		expect(result.status, result.stdout + result.stderr).toBe(0);
		expect(result.stdout).toContain("quit scenario passed");
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}

test("Pi quit keeps every agent, references and bounded processes, and terminates unbounded processes started here", () => {
	runQuitScenario(["unbounded", "child", "grandchild"]);
}, 40_000);
