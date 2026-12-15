import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { TIMEOUT_GRACE_MS, timeoutElapsed } from "./index.ts";

test("a remote timeout bounds how long an unreachable worker can run", () => {
	const startedAt = 1_000_000;
	expect(timeoutElapsed({ startedAt, timeoutMs: 60_000 }, startedAt + 60_000 + TIMEOUT_GRACE_MS)).toBe(false);
	expect(timeoutElapsed({ startedAt, timeoutMs: 60_000 }, startedAt + 60_001 + TIMEOUT_GRACE_MS)).toBe(true);
	// Unbounded (`timeout: none`) and legacy metadata never resolve this way.
	expect(timeoutElapsed({ startedAt }, Number.MAX_SAFE_INTEGER)).toBe(false);
	expect(timeoutElapsed({ timeoutMs: 1 }, Number.MAX_SAFE_INTEGER)).toBe(false);
});

function runScenario(prefix: string, fakeBabysit: string, metas: Record<string, object>, body: string): void {
	const dir = mkdtempSync(path.join(tmpdir(), prefix));
	const calls = path.join(dir, "calls.jsonl");
	const fake = path.join(dir, "babysit");
	writeFileSync(
		fake,
		`#!/usr/bin/env bun
import fs from 'node:fs';
const args = process.argv.slice(2);
let host = 'local'; if (args[0] === '--host') { host = args[1]; args.splice(0, 2); }
if (args[0] === '--dir') args.splice(0, 2);
const events = async sessions => {
	const emit = value => console.log(JSON.stringify(value));
	emit({ type: 'hello', protocol: 1 });
	emit({ type: 'snapshot', sessions });
	const rl = (await import('node:readline')).createInterface({ input: process.stdin });
	rl.on('line', line => emit({ type: 'synced', sync: JSON.parse(line).sync }));
	await new Promise(resolve => rl.on('close', resolve));
	process.exit(0);
};
fs.appendFileSync(${JSON.stringify(calls)}, JSON.stringify({ host, args, cwd: process.cwd(), dir: process.env.BABYSIT_DIR ?? null }) + '\\n');
if (args[0] === '--version') { console.log('babysit 0.16.0'); process.exit(0); }
// Session ids launched per host, so a registry can list them.
const launched = h => { try { return fs.readFileSync(${JSON.stringify(calls)} + '.' + h, 'utf8'); } catch { return undefined; } };
if (args[0] === 'run') fs.writeFileSync(${JSON.stringify(calls)} + '.' + host, args[args.indexOf('--id') + 1]);
${fakeBabysit}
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
const tools = new Map(); const hooks = new Map(); const messages = [];
extension({registerTool:t=>tools.set(t.name,t),on:(n,h)=>hooks.set(n,h),getActiveTools:()=>[],setActiveTools(){},getThinkingLevel:()=>'low',sendMessage:m=>messages.push(m)});
let widget;
const ctx={hasUI:true,mode:'tui',ui:{notify(){},setStatus(){throw new Error("the session list is a widget")},setWidget(_key,factory){widget=factory?.({requestRender(){}},{fg:(_,s)=>s});},theme:{fg:(_,s)=>s,bg:(_,s)=>s,bold:s=>s}},cwd:'/local/does-not-exist',isIdle:()=>true,sessionManager:{getSessionId:()=>'fake',getSessionFile:()=>'/tmp/s.jsonl'},model:{provider:'t',id:'t'}};
const call=async(name,args)=>{try {return await tools.get('babysit_'+name).execute('call',{description:'Verify remote '+name,...args},undefined,undefined,ctx);} catch(e){return {isError:true,content:[{text:e.message}],details:{}};}};
const callLog=()=>fs.readFileSync(${JSON.stringify(calls)},'utf8').trim().split('\\n').map(l=>JSON.parse(l));
const metaPath=id=>${JSON.stringify(meta)}+'/'+id+'.json';
const readMeta=id=>JSON.parse(fs.readFileSync(metaPath(id),'utf8'));
await hooks.get('session_start')({}, ctx);
${body}
await hooks.get('session_shutdown')({ reason: 'reload' });
console.log('remote zombie scenario passed');
`,
	);
	try {
		const result = spawnSync(process.execPath, [script], {
			cwd: import.meta.dir,
			env: { ...process.env, BABYSIT_SESSION_ID: "pi-test", PI_BABYSIT_CLI: fake, PI_BABYSIT_DIR: root, PI_BABYSIT_RETENTION_DAYS: "0" },
			encoding: "utf8",
			timeout: 60_000,
		});
		expect(result.status, result.stdout + result.stderr).toBe(0);
		expect(result.stdout).toContain("remote zombie scenario passed");
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}

test("a failed or unconfirmed remote launch is never tracked", () => {
	runScenario(
		"pi-remote-launch-",
		`
if (args[0] === 'run' && host === 'denied') { console.error('me@denied: Permission denied (publickey).'); process.exit(255); }
if (args[0] === 'run' && host === 'old') { console.error("error: unexpected argument '--no-tty' found"); process.exit(2); }
if (args[0] === 'run' && host === 'garbled') { console.log('not json'); process.exit(0); }
if (args[0] === 'run' && (host === 'good' || host === 'dropped')) {
	if (host === 'dropped') { console.error('Connection to dropped closed by remote host.'); process.exit(255); }
	console.log(JSON.stringify({ id: args[args.indexOf('--id') + 1] })); process.exit(0);
}
if (args[0] === 'events' && host === 'denied') { console.error('me@denied: Permission denied (publickey).'); process.exit(255); }
if (args[0] === 'events') await events((host === 'good' || host === 'dropped') && launched(host) ? [{ id: launched(host), state: 'running', alive: true }] : []);
console.error('unexpected ' + args.join(' ')); process.exit(1);
`,
		{},
		`
// Whatever the failure, an unconfirmed launch is reported and not persisted.
for (const host of ['denied', 'old', 'garbled']) {
	const result = await call('run', { host, name: host, command: 'true', continueAfterStart: true });
	assert(result.isError && result.content[0].text.includes('failed and is not tracked'), JSON.stringify(result));
	assert(!fs.existsSync(metaPath(host)), host + ' left tracking behind');
}
const old = await call('run', { host: 'old', name: 'old', command: 'true', continueAfterStart: true });
assert(old.content[0].text.includes('requires babysit 0.16.0 or newer on old'), JSON.stringify(old));
// A lost reply is resolved through the registry: the worker exists, so track it.
const dropped = await call('run', { host: 'dropped', name: 'dropped', command: 'true', continueAfterStart: true });
assert(!dropped.isError, JSON.stringify(dropped));
assert.equal(readMeta('dropped').host, 'dropped');
const ok = await call('run', { host: 'good', name: 'good', command: 'true', cwd: '/srv/app', continueAfterStart: true });
assert(!ok.isError, JSON.stringify(ok));
assert.equal(readMeta('good').host, 'good');
assert.equal(readMeta('good').parent, 'pi-test');
assert.equal(readMeta('good').namespace, undefined);
assert.equal(readMeta('good').registryDir, undefined);
assert.equal(readMeta('good').timeoutMs, 60_000);
const launch = callLog().find(c => c.host === 'good' && c.args[0] === 'run');
assert.deepEqual(launch.args.slice(launch.args.indexOf('--cwd'), launch.args.indexOf('--cwd') + 2), ['--cwd', '/srv/app']);
assert.deepEqual(launch.args.slice(-3), ['sh', '-c', 'true']);
assert.equal(launch.args[launch.args.indexOf('--id') + 1], readMeta('good').babysitId);
assert.match(readMeta('good').babysitId, /^good-[0-9a-f]{6}$/);
assert(!launch.args.includes('--namespace'), JSON.stringify(launch.args));
`,
	);
}, 40_000);

test("poller resolves unreachable sessions once their timeout has elapsed", () => {
	const now = Date.now();
	runScenario(
		"pi-remote-poll-",
		`
if (host === 'beta') { console.error('ssh: connect to host beta port 22: Connection refused'); process.exit(255); }
if (args[0] === 'events') await events([]);
console.error('error: session not found'); process.exit(1);
`,
		{
			"timed-out": { kind: "process", host: "beta", parent: "pi-test", notified: false, startedAt: now - 300_000, timeoutMs: 60_000 },
			"still-bounded": { kind: "process", host: "beta", parent: "pi-test", notified: false, startedAt: now, timeoutMs: 3_600_000 },
			unbounded: { kind: "process", host: "beta", parent: "pi-test", notified: false, startedAt: now - 300_000 },
		},
		`
await new Promise(r => setTimeout(r, 4_000));
const statusText = widget?.render(200).join("\\n") ?? "";
assert.equal(readMeta('timed-out').remoteTerminalState, 'dead');
assert(readMeta('timed-out').remoteTerminalNote.includes('timeout has elapsed'), readMeta('timed-out').remoteTerminalNote);
assert.equal(readMeta('still-bounded').remoteTerminalState, undefined);
assert.equal(readMeta('unbounded').remoteTerminalState, undefined);
const text = JSON.stringify(messages);
assert(text.includes('timed-out'), text);
assert(!text.includes('still-bounded') && !text.includes('unbounded'), text);
assert(!statusText.includes('timed-out'), statusText);
assert(statusText.includes('still-bounded') && statusText.includes('unbounded'), statusText);
`,
	);
}, 40_000);
