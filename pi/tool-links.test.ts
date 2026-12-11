import { expect, test } from "bun:test";
import { mkdtempSync, mkdirSync, readFileSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";

test("tool rendering links session ids to babysit:// URLs without changing model-visible content", () => {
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
let hyperlinks=true;
mock.module(tuiPath,()=>({...tui,getCapabilities:()=>({...capabilities,hyperlinks})}));
const {default:extension}=await import(${JSON.stringify(path.join(import.meta.dir, "index.ts"))});
const tools=new Map();
extension({registerTool:t=>tools.set(t.name,t),on(){},registerMessageRenderer(){},registerCommand(){},getActiveTools:()=>[],getThinkingLevel:()=>'low',sendMessage(){}});
const theme={fg:(_,s)=>s,bg:(_,s)=>s,bold:s=>s};
const ctx={hasUI:false,cwd:'/tmp',sessionManager:{getSessionId:()=>'links',getSessionFile:()=>undefined}};
const url='babysit://open?host=ts%3A%2F%2Fyusuke-t4&session=job-3f9a1c';
const linked='\\x1b]8;;'+url+'\\x1b\\\\job\\x1b]8;;\\x1b\\\\';
const rendered=component=>component.render(200).join('\\n');
// The model-visible result never carries the URL or OSC 8 sequences.
const checked=await tools.get('babysit_check').execute('c',{description:'Inspect the job',id:'job'},undefined,undefined,ctx);
assert(!checked.isError,JSON.stringify(checked));
const checkedText=JSON.stringify(checked.content);
assert(!checkedText.includes('babysit://')&&!checkedText.includes('\\\\u001b]8'),checkedText);
// Calls of check/send/wait/kill link the target id; unknown ids stay plain.
for(const name of ['babysit_check','babysit_send','babysit_wait','babysit_kill']) {
 const call=rendered(tools.get(name).renderCall({description:'Do it',id:'job'},theme,{}));
 assert(call.includes(linked),name+': '+JSON.stringify(call));
 assert(!rendered(tools.get(name).renderCall({description:'Do it',id:'unknown'},theme,{})).includes('babysit://'));
}
assert(rendered(tools.get('babysit_wait').renderCall({description:'Wait',ids:['job','unknown']},theme,{})).includes(linked));
// babysit_run and babysit_wait results link the id; the content object is untouched.
const runResult={content:[{type:'text',text:'Process started (id: job).'}],details:{id:'job',kind:'process',status:'started'}};
const before=JSON.stringify(runResult);
assert(rendered(tools.get('babysit_run').renderResult(runResult,{expanded:false,isPartial:false},theme,{isError:false})).includes(linked));
assert.equal(JSON.stringify(runResult),before);
const waitResult={content:[{type:'text',text:'done'}],details:{completions:[{id:'job',status:'success',runtime:'1s'}]}};
assert(rendered(tools.get('babysit_wait').renderResult(waitResult,{expanded:false},theme,{})).includes(linked));
// Without hyperlink support nothing is linked.
hyperlinks=false;
assert(!rendered(tools.get('babysit_check').renderCall({description:'Do it',id:'job'},theme,{})).includes('babysit://'));
assert(!rendered(tools.get('babysit_run').renderResult(runResult,{expanded:false,isPartial:false},theme,{isError:false})).includes('babysit://'));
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
