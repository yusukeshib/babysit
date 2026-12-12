import { expect, test } from "bun:test";
import { mkdtempSync, mkdirSync, readFileSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";

// Links to sessions on this machine name its tailnet host (`ts://<name>`) when
// `babysit tailnet status --json` reports one, else `local`; remote hosts are
// unchanged, and the lookup runs once, not per link.
for (const reported of [true, false]) {
	test(`local session links ${reported ? "use the reported ts:// host" : "stay local without a tailnet host"}`, () => {
		const dir = mkdtempSync(path.join(tmpdir(), "pi-link-host-"));
		const root = path.join(dir, "root");
		const cli = path.join(dir, "babysit");
		const calls = path.join(dir, "calls.log");
		const version = JSON.parse(readFileSync(path.join(import.meta.dir, "package.json"), "utf8")).version;
		const meta = path.join(root, "links", "meta");
		mkdirSync(meta, { recursive: true });
		writeFileSync(calls, "");
		writeFileSync(path.join(meta, "job.json"), JSON.stringify({ kind: "process", description: "Local job", namespace: "pi/links", babysitId: "job-1", startedAt: Date.now() }));
		writeFileSync(path.join(meta, "far.json"), JSON.stringify({ kind: "process", description: "Remote job", host: "user@server", namespace: "pi/links", babysitId: "far-1", startedAt: Date.now() }));
		const status = reported
			? { node: "babysit-yusuke-t4", version, auth: "authorized", ipv4: "100.64.0.9", listening: true, host: "ts://yusuke-t4" }
			: { node: "babysit-yusuke-t4", version, auth: "needs_login", listening: false };
		writeFileSync(cli, `#!/usr/bin/env bun
import fs from 'node:fs';
const args=process.argv.slice(2);
fs.appendFileSync(${JSON.stringify(calls)}, args.join(' ')+'\\n');
if(args[0]==='--version') console.log('babysit ${version}');
else if(args[0]==='tailnet') console.log(${JSON.stringify(JSON.stringify(status))});
else if(args.includes('events')) {const emit=v=>console.log(JSON.stringify(v)); emit({type:'hello',protocol:1}); emit({type:'snapshot',sessions:[]}); const rl=(await import('node:readline')).createInterface({input:process.stdin}); rl.on('line',line=>emit({type:'synced',sync:JSON.parse(line).sync})); await new Promise(r=>rl.on('close',r));}
else process.exit(1);
`, { mode: 0o755 });
		const script = path.join(dir, "scenario.ts");
		writeFileSync(script, `
import assert from 'node:assert/strict';
import fs from 'node:fs';
const mod=await import(${JSON.stringify(path.join(import.meta.dir, "index.ts"))});
// Before the extension starts, nothing is looked up.
assert.equal(mod.sessionLink('local','x'),'babysit://open?host=local&session=x');
const hooks=new Map();
mod.default({registerTool(){},on:(n,h)=>hooks.set(n,h),registerMessageRenderer(){},registerCommand(){},getActiveTools:()=>[],setActiveTools(){},getThinkingLevel:()=>'low',sendMessage(){}});
const ctx={hasUI:false,cwd:'/tmp',sessionManager:{getSessionId:()=>'links',getSessionFile:()=>undefined}};
await hooks.get('session_start')({},ctx);
await mod.startSelfHostLookup();
const local=${JSON.stringify(reported ? "ts%3A%2F%2Fyusuke-t4" : "local")};
for(let i=0;i<20;i++) {
 assert.equal(mod.sessionToolLink('job').url,'babysit://open?host='+local+'&session=job-1');
 assert.equal(mod.sessionLink('local','job-1'),'babysit://open?host='+local+'&session=job-1');
 assert.equal(mod.sessionToolLink('far').url,'babysit://open?host=user%40server&session=far-1');
 assert.equal(mod.sessionLink('ts://other','x'),'babysit://open?host=ts%3A%2F%2Fother&session=x');
}
await new Promise(r=>setTimeout(r,200));
const lookups=fs.readFileSync(${JSON.stringify(calls)},'utf8').split('\\n').filter(l=>l.startsWith('tailnet'));
assert.deepEqual(lookups,['tailnet status --json']);
await hooks.get('session_shutdown')({reason:'reload'},ctx);
process.exit(0);
`);
		try {
			const result = spawnSync(process.execPath, [script], {
				cwd: import.meta.dir,
				env: { ...process.env, HOME: dir, PI_BABYSIT_CLI: cli, PI_BABYSIT_DIR: root, PI_BABYSIT_RETENTION_DAYS: "0" },
				encoding: "utf8", timeout: 20_000,
			});
			expect(result.status, result.stdout + result.stderr).toBe(0);
		} finally { rmSync(dir, { recursive: true, force: true }); }
	}, 30_000);
}

test("parseSelfHost accepts only a listening ts:// host", async () => {
	const { parseSelfHost } = await import("./index.ts");
	expect(parseSelfHost('{"listening":true,"host":"ts://yusuke-t4"}')).toBe("ts://yusuke-t4");
	expect(parseSelfHost('{"listening":false,"host":"ts://yusuke-t4"}')).toBeUndefined();
	expect(parseSelfHost('{"listening":true}')).toBeUndefined();
	expect(parseSelfHost('{"listening":true,"host":"local"}')).toBeUndefined();
	expect(parseSelfHost("garbage")).toBeUndefined();
});
