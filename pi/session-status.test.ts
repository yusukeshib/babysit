import { expect, test } from "bun:test";
import { mkdtempSync, mkdirSync, readFileSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";

test("TUI session widget lists the active sessions, links their ids when supported, and clears on shutdown", () => {
	const dir = mkdtempSync(path.join(tmpdir(), "pi status ' test-"));
	const root = path.join(dir, "session root");
	const cli = path.join(dir, "babysit ' cli");
	const state = path.join(dir, "state.json");
	const version = JSON.parse(readFileSync(path.join(import.meta.dir, "package.json"), "utf8")).version;
	const meta = path.join(root, "status-test", "meta");
	mkdirSync(meta, { recursive: true });
	const localId = "process'quoted";
	const agentId = "local-agent";
	const remoteId = "remote-process";
	// Sessions this pi (babysit session pi-status) started: the widget lists those.
const parent = "pi-status";
	for (const [id, value] of [
		[localId, { kind: "process", description: "Build locally", parent }],
		[agentId, { kind: "subagent", task: "Legacy agent task", parent }],
		[remoteId, { kind: "process", description: "Remote build", host: "user@server", parent, babysitId: "remote-it's" }],
	] as const) writeFileSync(path.join(meta, `${id}.json`), JSON.stringify(value));
	writeFileSync(state, JSON.stringify({ calls: [] }));
	writeFileSync(cli, `#!/usr/bin/env bun
import fs from 'node:fs';
const file=process.env.FAKE_LOG_STATE;
const state=JSON.parse(fs.readFileSync(file,'utf8'));
const args=process.argv.slice(2);
// Atomic: concurrent fake calls must never read a half-written state.
const save=()=>{const tmp=file+'.'+process.pid+'.tmp'; fs.writeFileSync(tmp,JSON.stringify(state)); fs.renameSync(tmp,file);};
state.calls.push({args});
save();
if(args[0]==='--version') console.log('babysit ${version}');
else if(args.includes('events')) {const emit=v=>console.log(JSON.stringify(v)); emit({type:'hello',protocol:1}); emit({type:'snapshot',sessions:args.includes('--host')?[{id:"remote-it's",state:'running'}]:[{id:${JSON.stringify(localId)},state:'running'},{id:${JSON.stringify(agentId)},state:'running'}]}); const rl=(await import('node:readline')).createInterface({input:process.stdin}); rl.on('line',line=>emit({type:'synced',sync:JSON.parse(line).sync})); await new Promise(r=>rl.on('close',r));}
else if(args.includes('log')&&args.includes('--json')) console.log(JSON.stringify({text:'',offset:0,done:false}));
// Like a real follower, block until stopped, but end once the test is over:
// its parent died (reparented) or its scratch state was removed. Sleep between checks.
else if(args.includes('log')&&args.includes('--follow')) {const parent=process.ppid; while(process.ppid===parent&&fs.existsSync(file)) await new Promise(r=>setTimeout(r,250)); process.exit(0);}
else if(args.includes('log')) console.log('selected log');
else if(args.includes('screenshot')) console.log('selected screen');
else process.exit(1);
`, { mode: 0o755 });
	const script = path.join(dir, "scenario.ts");
	writeFileSync(script, `
import assert from 'node:assert/strict';
import fs from 'node:fs';
import {spawnSync} from 'node:child_process';
import {mock} from 'bun:test';
const tuiPath=${JSON.stringify(import.meta.resolve("@earendil-works/pi-tui"))};
const tui=await import(tuiPath);
let hyperlinks=false;
// The mock replaces the live namespace, so capture the real capabilities first.
const capabilities=tui.getCapabilities();
mock.module(tuiPath,()=>({...tui,getCapabilities:()=>({...capabilities,hyperlinks})}));
const {default:extension}=await import(${JSON.stringify(path.join(import.meta.dir, "index.ts"))});
const hooks=new Map(), messages=[], widgets=[];
let renders=0;
extension({registerTool(){},on:(n,h)=>hooks.set(n,h),getActiveTools:()=>[],setActiveTools(){},getThinkingLevel:()=> 'low',sendMessage:m=>messages.push(m)});
const theme={fg:(_,s)=>s,bg:(_,s)=>s,bold:s=>s};
let component;
const ctx={hasUI:true,mode:'tui',cwd:${JSON.stringify(import.meta.dir)},isIdle:()=>true,ui:{setWidget:(key,factory,options)=>{widgets.push([key,typeof factory,options]); component=factory?factory({requestRender:()=>renders++},theme):undefined;},setStatus:()=>assert.fail('the session list is a widget, not a status'),notify(){},theme},sessionManager:{getSessionId:()=> 'status-test',getSessionFile:()=>undefined}};
const read=()=>JSON.parse(fs.readFileSync(process.env.FAKE_LOG_STATE,'utf8'));
const until=async(predicate,what)=>{for(let i=0;i<100&&!predicate();i++) await new Promise(r=>setTimeout(r,50)); assert(predicate(),what+': '+JSON.stringify({widgets,calls:read().calls.map(c=>c.args.join(' '))}));};
const rows=()=>component.render(70).map(line=>line.trimEnd());
await hooks.get('session_start')({},ctx);
await until(()=>widgets.length>0,'the poller must publish the widget');
assert.deepEqual(widgets,[['pi-babysit','function',{placement:'aboveEditor'}]]);
// Oldest first (none has a start time here, so by id); without a description
// the title is the task; another host is named.
const pad=(left,right)=>left.padEnd(70-right.length)+right;
assert.deepEqual(rows(),[
 '▾ 1 agent, 2 processes running',
 pad('  @ Legacy agent task','local-agent'),
 pad('  $ Build locally',"process'quoted"),
 pad('  $ Remote build','remote-process  user@server'),
]);
// Process logs are never read for the widget.
assert(!read().calls.some(c=>c.args.includes('log')&&!c.args.includes('--raw')),'widget must not read process logs');
// Ticks with the same sessions render nothing more.
await new Promise(r=>setTimeout(r,1000));
assert.equal(widgets.length,1);
assert.equal(renders,0);
// With hyperlink support only each id links to its session on its host; the
// same component is updated in place.
hyperlinks=true;
await until(()=>renders>0,'enabling links must rerender');
assert.equal(widgets.length,1);
const link=(host,id,text)=>'\\x1b]8;;babysit://open?host='+host+'&session='+id+'\\x1b\\\\'+text+'\\x1b]8;;\\x1b\\\\';
const linked=rows();
assert(linked[1].startsWith('  @ Legacy agent task ')&&linked[1].endsWith(link('local','local-agent','local-agent')),linked[1]);
assert(linked[2].endsWith(link('local',"process'quoted","process'quoted")),linked[2]);
assert(linked[3].endsWith(link('user%40server',"remote-it's",'remote-process')+'  user@server'),linked[3]);
await new Promise(r=>setTimeout(r,500));
assert.equal(renders,1);
// Reload and session switches start the next instance without a widget.
await hooks.get('session_shutdown')({reason:'reload'},ctx);
assert.deepEqual(widgets.at(-1),['pi-babysit','undefined',undefined]);
assert.equal(widgets.length,2);
`);
	try {
		const result = spawnSync(process.execPath, [script], {
			cwd: import.meta.dir,
			env: { ...process.env, BABYSIT_SESSION_ID: parent, HOME: dir, PI_BABYSIT_CLI: cli, PI_BABYSIT_DIR: root, PI_BABYSIT_RETENTION_DAYS: "0", FAKE_LOG_STATE: state },
			encoding: "utf8", timeout: 20_000,
		});
		expect(result.status, result.stdout + result.stderr).toBe(0);
	} finally { rmSync(dir, { recursive: true, force: true }); }
}, 30_000);
