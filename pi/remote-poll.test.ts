import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";

// Runs the extension's background poller for `waitMs` against a fake babysit
// CLI where `beta` is unreachable, `alpha` lists one exited worker, and every
// other host lists nothing. `metas` seeds the session's metadata directory and
// `assertions` runs after shutdown with `lines`, `connects`, `messages`,
// `widgetText`, and `readMeta(id)` in scope.
function runPollScenario(metas: Record<string, object>, waitMs: number, assertions: string): void {
	const dir = mkdtempSync(path.join(tmpdir(), "pi-remote-poll-"));
	const calls = path.join(dir, "calls.log");
	const fake = path.join(dir, "babysit");
	writeFileSync(
		fake,
		`#!/usr/bin/env bun
import fs from 'node:fs';
const args = process.argv.slice(2);
let host = 'local'; if (args[0] === '--host') { host = args[1]; args.splice(0, 2); }
if (args[0] === '--dir') args.splice(0, 2);
fs.appendFileSync(${JSON.stringify(calls)}, host + ' ' + args.join(' ') + '\\n');
if (args[0] === '--version') console.log('babysit 0.16.0');
else if (host === 'beta') { console.error('ssh: connect to host beta: Connection refused'); process.exit(255); }
else if (args[0] === 'events') {
	const emit = value => console.log(JSON.stringify(value));
	emit({ type: 'hello', protocol: 1 });
	emit({ type: 'snapshot', sessions: host === 'alpha' ? [{ id: 'done', state: 'exited', exit_code: 0, alive: false }] : [] });
	const rl = (await import('node:readline')).createInterface({ input: process.stdin });
	rl.on('line', line => emit({ type: 'synced', sync: JSON.parse(line).sync }));
	await new Promise(resolve => rl.on('close', resolve));
}
else { console.error('error: session not found'); process.exit(1); }
`,
		{ mode: 0o755 },
	);
	const root = path.join(dir, "root");
	const meta = path.join(root, "fake", "meta");
	mkdirSync(meta, { recursive: true });
	for (const [id, value] of Object.entries(metas)) writeFileSync(path.join(meta, `${id}.json`), JSON.stringify(value));
	const script = path.join(dir, "scenario.ts");
	writeFileSync(
		script,
		`
import assert from 'node:assert/strict';
import fs from 'node:fs';
import extension from ${JSON.stringify(path.join(import.meta.dir, "index.ts"))};
const hooks = new Map(); const messages = [];
extension({registerTool(){},on:(n,h)=>hooks.set(n,h),registerCommand(){},registerMessageRenderer(){},getActiveTools:()=>[],setActiveTools(){},getThinkingLevel:()=>'low',sendMessage:m=>messages.push(m)});
let widget;
const ctx={hasUI:true,mode:'tui',ui:{notify(){},setWidget(_name,factory){widget=typeof factory==='function'?factory({requestRender(){}}):undefined;},theme:{fg:(_,s)=>s,bg:(_,s)=>s,bold:s=>s}},cwd:'/tmp',isIdle:()=>true,sessionManager:{getSessionId:()=>'fake',getSessionFile:()=>'/tmp/s.jsonl'},model:{provider:'t',id:'t'}};
await hooks.get('session_start')({}, ctx);
await new Promise(r => setTimeout(r, ${waitMs}));
const widgetText = widget ? widget.render(200).join('\\n') : '';
await hooks.get('session_shutdown')({ reason: 'reload' });
const lines = fs.readFileSync(${JSON.stringify(calls)}, 'utf8').trim().split('\\n');
const connects = host => lines.filter(l => l === host + ' events --namespace pi/fake').length;
const readMeta = id => JSON.parse(fs.readFileSync(${JSON.stringify(meta)} + '/' + id + '.json', 'utf8'));
${assertions}
console.log('remote poll scenario passed');
`,
	);
	try {
		const result = spawnSync(process.execPath, [script], {
			cwd: import.meta.dir,
			env: { ...process.env, PI_BABYSIT_CLI: fake, PI_BABYSIT_DIR: root, PI_BABYSIT_RETENTION_DAYS: "0" },
			encoding: "utf8",
			timeout: 60_000,
		});
		expect(result.status, result.stdout + result.stderr).toBe(0);
		expect(result.stdout).toContain("remote poll scenario passed");
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}

// The background poller must not contact hosts whose tracked sessions are all
// settled, and must back off hosts that cannot be reached. A terminal state
// persisted before the outage stays final instead of reverting to "unknown".
test("poller skips settled remote hosts and backs off unreachable ones", () => {
	runPollScenario(
		{
			done: { kind: "process", host: "alpha", namespace: "pi/fake", remoteTerminalState: "exited", notified: true },
			lost: { kind: "process", host: "beta", namespace: "pi/fake" },
			"finished-offline": {
				kind: "process",
				host: "beta",
				namespace: "pi/fake",
				remoteTerminalState: "exited",
				remoteExitCode: 3,
				notified: true,
			},
		},
		16_000,
		`
// The settled alpha session is observed at most once, then never again.
assert(connects('alpha') <= 1, 'alpha dialed ' + connects('alpha') + ' times');
// A lost host is re-dialed at most once per 2.5s even though local ticks are
// faster. Without backoff beta would be dialed 7 times in 16s; with it the
// third failure defers the next attempt by 5s and the fourth by 10s.
assert(connects('beta') >= 3 && connects('beta') <= 4, 'beta dialed ' + connects('beta') + ' times');
// Local status is read from disk, never through the CLI.
assert(!lines.some(l => l.startsWith('local ') && l !== 'local --version'), lines.join('\\n'));
assert.equal(messages.length, 0, JSON.stringify(messages));
// The unreachable session stays unknown; the finished one never reappears as running.
assert(widgetText.includes('lost') && widgetText.includes('status unknown'), widgetText);
assert(!widgetText.includes('finished-offline'), widgetText);
`,
	);
}, 40_000);

// A reachable host that does not list a tracked worker (its record was removed
// on the host) resolves it as dead once, with no registration grace: launches
// are tracked only after babysit registered them. Metadata from before
// pi-babysit 0.10.0 is resolved locally without contacting its host.
test("poller resolves missing and legacy remote workers", () => {
	runPollScenario(
		{
			missing: { kind: "process", host: "gamma", namespace: "pi/fake", babysitId: "missing-abc123", notified: false, startedAt: Date.now() },
			legacy: { kind: "process", host: "delta", remoteId: "pi-old", notified: false, startedAt: Date.now() },
			// Before namespaces, sessions lived in per-pi-session state roots.
			"root-local": { kind: "process", registryDir: "/old/root", notified: false, startedAt: Date.now() },
			"root-remote": { kind: "process", host: "epsilon", registryDir: "~/.pi-babysit-remote/x", notified: false, startedAt: Date.now() },
		},
		3_000,
		`
const text = JSON.stringify(messages);
assert(text.includes('missing') && text.includes("not in the babysit registry on gamma"), text);
assert(text.includes('legacy') && text.includes('no longer tracked') && text.includes('pi-old'), text);
assert.equal(readMeta('missing').remoteTerminalState, 'dead');
assert.equal(readMeta('missing').notified, true);
assert.equal(readMeta('legacy').remoteTerminalState, 'dead');
assert.equal(readMeta('legacy').notified, true);
assert(text.includes('root-local') && text.includes('/old/root'), text);
assert(text.includes('root-remote') && text.includes('epsilon'), text);
for (const id of ['root-local', 'root-remote']) assert.equal(readMeta(id).remoteTerminalState, 'dead');
assert.equal(connects('delta'), 0);
assert.equal(connects('epsilon'), 0);
assert(!lines.some(l => l.startsWith('local events')), lines.join('\\n'));
assert.equal(connects('gamma'), 1);
assert(!widgetText.includes('missing') && !widgetText.includes('legacy'), widgetText);
`,
	);
}, 40_000);
