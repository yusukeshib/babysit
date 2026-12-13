import { expect, test } from "bun:test";
import { mkdtempSync, mkdirSync, readFileSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";

test("model-visible tool content never carries babysit:// URLs, even when the terminal supports hyperlinks", () => {
	const dir = mkdtempSync(path.join(tmpdir(), "pi-tool-links-"));
	const root = path.join(dir, "root");
	const cli = path.join(dir, "babysit");
	const version = JSON.parse(readFileSync(path.join(import.meta.dir, "package.json"), "utf8")).version;
	const meta = path.join(root, "meta");
	mkdirSync(meta, { recursive: true });
	writeFileSync(path.join(meta, "job.json"), JSON.stringify({
		kind: "process", description: "Remote job", host: "ts://yusuke-t4", namespace: "pi/links", babysitId: "job-3f9a1c", startedAt: Date.now(),
	}));
	writeFileSync(cli, `#!/usr/bin/env bun
const args=process.argv.slice(2);
if(args[0]==='--version') console.log('babysit ${version}');
else if(args.includes('events')) {const emit=v=>console.log(JSON.stringify(v)); emit({type:'hello',protocol:1}); emit({type:'snapshot',sessions:args.includes('--host')?[{id:'job-3f9a1c',state:'running'}]:[]}); const rl=(await import('node:readline')).createInterface({input:process.stdin}); rl.on('line',line=>emit({type:'synced',sync:JSON.parse(line).sync})); await new Promise(r=>rl.on('close',r));}
else if(args.includes('log')) console.log('selected log');
else process.exit(1);
`, { mode: 0o755 });
	const script = path.join(dir, "scenario.ts");
	writeFileSync(script, `
import assert from 'node:assert/strict';
import {mock} from 'bun:test';
const tuiPath=${JSON.stringify(import.meta.resolve("@earendil-works/pi-tui"))};
const tui=await import(tuiPath);
const capabilities=tui.getCapabilities();
mock.module(tuiPath,()=>({...tui,getCapabilities:()=>({...capabilities,hyperlinks:true})}));
const {default:extension}=await import(${JSON.stringify(path.join(import.meta.dir, "index.ts"))});
const tools=new Map();
extension({registerTool:t=>tools.set(t.name,t),on(){},getActiveTools:()=>[],getThinkingLevel:()=>'low',sendMessage(){}});
const ctx={hasUI:false,cwd:'/tmp',sessionManager:{getSessionId:()=>'links',getSessionFile:()=>undefined}};
// The model-visible result never carries the URL or OSC 8 sequences.
const checked=await tools.get('babysit_check').execute('c',{description:'Inspect the job',id:'job'},undefined,undefined,ctx);
assert(!checked.isError,JSON.stringify(checked));
const checkedText=JSON.stringify(checked.content);
assert(!checkedText.includes('babysit://')&&!checkedText.includes('\\\\u001b]8'),checkedText);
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
