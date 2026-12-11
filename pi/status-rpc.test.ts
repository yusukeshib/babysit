import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";

test("RPC re-sends the active status line periodically, clears it once when idle, spawns no CLI per tick, and delivers process completion once", () => {
const dir = mkdtempSync(path.join(tmpdir(), "pi-status-rpc-"));
const root = path.join(dir, "root");
const meta = path.join(root, "rpc-test", "meta");
// The scenario's HOME is `dir`, so the default babysit registry is dir/.babysit.
const session = path.join(dir, ".babysit", "sessions", "job");
const calls = path.join(dir, "calls.log");
const cli = path.join(dir, "babysit");
	const realCli = Bun.which(process.env.PI_BABYSIT_CLI ?? "babysit");
	expect(realCli).not.toBeNull();
mkdirSync(meta, { recursive: true });
mkdirSync(session, { recursive: true });
writeFileSync(path.join(meta, "job.json"), JSON.stringify({
kind: "process", command: "fixture", description: "Background fixture", startedAt: Date.now(), namespace: "pi/rpc-test",
}));
writeFileSync(path.join(session, "output.log"), "\x1b[32mfixture output\x1b[0m\r\n");
writeFileSync(calls, "");
writeFileSync(cli, `#!/usr/bin/env bun
import fs from 'node:fs';
const args = process.argv.slice(2);
fs.appendFileSync(${JSON.stringify(calls)}, args.join(' ') + '\\n');
if (args[0] === '--version') console.log('babysit 0.16.0');
else if (args.includes('events') || args.includes('log')) {
 // Registry observation and log reads are the real babysit over the fixture layout.
 const { spawnSync } = await import('node:child_process');
 process.exit(spawnSync(${JSON.stringify(realCli)}, args, { stdio: 'inherit' }).status ?? 1);
}
else { console.error('unexpected command: ' + args.join(' ')); process.exit(1); }
`, { mode: 0o755 });
const script = path.join(dir, "scenario.ts");
writeFileSync(script, `
import assert from 'node:assert/strict';
import fs from 'node:fs';
import {spawn} from 'node:child_process';
import extension from ${JSON.stringify(path.join(import.meta.dir, "index.ts"))};
const session = ${JSON.stringify(session)};
// Stand-in babysit supervisor: alive while running, gone after the exit.
const supervisor = spawn('sleep', ['30'], {stdio:'ignore'});
fs.writeFileSync(session + '/meta.json', JSON.stringify({id:'job', cmd:['fixture'], babysit_pid: supervisor.pid, started_at: new Date().toISOString(), namespace:'pi/rpc-test'}));
const status = (state, exit_code) => fs.writeFileSync(session + '/status.json', JSON.stringify({state, child_pid: null, exit_code, last_change: new Date().toISOString()}));
status('running', null);
const hooks = new Map(), messages = [], uiRequests = [];
let complete;
const completion = new Promise(resolve => { complete = resolve; });
extension({registerTool(){}, on:(name, handler)=>hooks.set(name, handler), registerCommand(){}, registerMessageRenderer(){}, getActiveTools:()=>[], getThinkingLevel:()=>'low', sendMessage:message=>{messages.push(message);complete();}});
const ctx = {
 hasUI:true, mode:'rpc', cwd:${JSON.stringify(import.meta.dir)}, isIdle:()=>true,
 ui:{setStatus:(...args)=>uiRequests.push(['setStatus', ...args]), notify:(...args)=>uiRequests.push(['notify', ...args]), theme:{fg:(_,s)=>s,bg:(_,s)=>s,bold:s=>s}},
 sessionManager:{getSessionId:()=>'rpc-test',getSessionFile:()=>undefined},
};
let shutDown = false;
try {
 await hooks.get('session_start')({}, ctx);
 await new Promise(resolve => setTimeout(resolve, 1500));
 // RPC always links the item and re-sends the same text every interval while active.
 const shown = ['setStatus', 'pi-babysit', '\\x1b]8;;babysit://open?host=local&session=job\\x1b\\\\Background fixture\\x1b]8;;\\x1b\\\\'];
 assert(uiRequests.length >= 3 && uiRequests.every(r => JSON.stringify(r) === JSON.stringify(shown)), 'active status must be re-sent periodically: ' + JSON.stringify(uiRequests));
 assert.equal(messages.length, 0, 'a running session must not notify');
 status('exited', 0);
 const exitedAt = Date.now();
 supervisor.kill();
 let timeout;
 try {
  await Promise.race([completion, new Promise((_, reject)=>{timeout=setTimeout(()=>reject(new Error('missing completion notification')), 5_000);})]);
 } finally { clearTimeout(timeout); }
 assert(Date.now() - exitedAt < 1500, 'completion took ' + (Date.now() - exitedAt) + 'ms');
 await new Promise(resolve => setTimeout(resolve, 1000));
 assert.equal(messages.length, 1, 'completion must not be repeated');
 assert(messages[0].content.includes('fixture output'));
 assert(!messages[0].content.includes('\\x1b'), 'output must be stripped of terminal controls');
 assert(messages[0].content.includes('Background fixture'));
 const cleared = uiRequests.findIndex(r => r[2] === undefined);
 assert(cleared > 0 && uiRequests.slice(0, cleared).every(r => JSON.stringify(r) === JSON.stringify(shown)), JSON.stringify(uiRequests));
 assert.equal(uiRequests.length, cleared + 1, 'idle must clear once and stop re-sending');
 const idleCount = uiRequests.length;
 await new Promise(resolve => setTimeout(resolve, 1000));
 assert.equal(uiRequests.length, idleCount, 'no re-send while idle');
 const spawned = fs.readFileSync(${JSON.stringify(calls)}, 'utf8').trim().split('\\n').filter(Boolean);
 // One self-host lookup (unavailable here, so links stay local and it is not retried per tick),
 // one resident registry stream and one log read for the completion; nothing per tick.
 assert.equal(spawned.filter(c => c === 'tailnet status --json').length, 1, spawned.join(', '));
 assert.deepEqual(spawned.filter(c => c !== 'tailnet status --json'), ['--version', 'events --namespace pi/rpc-test', 'log -s job'], 'polling must not spawn the babysit CLI per tick: ' + spawned.join(', '));
 await hooks.get('session_shutdown')({reason:'reload'}, ctx);
 shutDown = true;
 assert.equal(uiRequests.length, idleCount, 'shutdown with no status shown must not publish');
} finally {
 supervisor.kill();
 if (!shutDown) await hooks.get('session_shutdown')({reason:'reload'}, ctx);
}
`);
	try {
		const result = spawnSync(process.execPath, [script], {
			cwd: import.meta.dir,
			env: { ...process.env, HOME: dir, PI_BABYSIT_CLI: cli, PI_BABYSIT_DIR: root, PI_BABYSIT_RETENTION_DAYS: "0", PI_BABYSIT_STATUS_INTERVAL: "300ms" },
			encoding: "utf8", timeout: 25_000,
		});
		expect(result.status, result.stdout + result.stderr).toBe(0);
		expect(result.stdout).toBe("");
		expect(result.stderr).toBe("");
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}, 30_000);
