import { expect, test } from "bun:test";
import { mkdtempSync, mkdirSync, readFileSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";

test("TUI status line names the active sessions, links them when supported, and clears on shutdown", () => {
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
	const namespace = "pi/status-test";
	for (const [id, value] of [
		[localId, { kind: "process", description: "Build locally", namespace }],
		[agentId, { kind: "subagent", task: "Legacy agent task", namespace }],
		[remoteId, { kind: "process", description: "Remote build", host: "user@server", namespace, babysitId: "remote-it's" }],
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
const commands=new Map(), hooks=new Map(), messages=[], statuses=[];
let selected;
extension({registerTool(){},on:(n,h)=>hooks.set(n,h),registerMessageRenderer(){},registerCommand:(n,c)=>commands.set(n,c),getActiveTools:()=>[],setActiveTools(){},getThinkingLevel:()=> 'low',sendMessage:m=>messages.push(m)});
const ctx={hasUI:true,mode:'tui',cwd:${JSON.stringify(import.meta.dir)},isIdle:()=>true,ui:{setStatus:(...args)=>statuses.push(args),setWidget:()=>assert.fail('the session list is a status, not a widget'),notify(){},theme:{fg:(_,s)=>s,bg:(_,s)=>s,bold:s=>s},select:async(_title,labels)=>labels.find(label=>label.includes(selected))},sessionManager:{getSessionId:()=> 'status-test',getSessionFile:()=>undefined}};
const read=()=>JSON.parse(fs.readFileSync(process.env.FAKE_LOG_STATE,'utf8'));
const until=async(predicate,what)=>{for(let i=0;i<100&&!predicate();i++) await new Promise(r=>setTimeout(r,50)); assert(predicate(),what+': '+JSON.stringify({statuses,calls:read().calls.map(c=>c.args.join(' '))}));};
await hooks.get('session_start')({},ctx);
// Newest first (none has a start time here, so by id); names only, no icons or kind marks.
await until(()=>statuses.length>0,'the poller must publish the status');
assert.deepEqual(statuses,[['pi-babysit','Remote build · Build locally · local-agent']]);
// Process logs are never read for the status.
assert(!read().calls.some(c=>c.args.includes('log')&&!c.args.includes('--raw')),'status must not read process logs');
// Ticks with the same sessions publish nothing more.
await new Promise(r=>setTimeout(r,1000));
assert.equal(statuses.length,1);
// With hyperlink support each item links to its session on its host.
hyperlinks=true;
await until(()=>statuses.length>1,'enabling links must republish');
const link=(host,id,text)=>'\\x1b]8;;babysit://open?host='+host+'&session='+id+'\\x1b\\\\'+text+'\\x1b]8;;\\x1b\\\\';
assert.deepEqual(statuses[1],['pi-babysit',[
 link('user%40server',"remote-it's",'Remote build'),
 link('local',"process'quoted",'Build locally'),
 // Without a description the name is the babysit session id.
 link('local','local-agent','local-agent'),
].join(' · ')]);
await new Promise(r=>setTimeout(r,500));
assert.equal(statuses.length,2);
// The keyboard picker keeps the session's log command for manual copying.
for(const [id,expectedArgs] of [
 [${JSON.stringify(localId)},['log','-s',${JSON.stringify(localId)}]],
 [${JSON.stringify(remoteId)},['--host','user@server','log','-s',"remote-it's"]],
]) {
 selected=id; await commands.get('babysit').handler('',ctx);
 const command=/\\*\\*Log command\\*\\*\\n\`\`\`sh\\n(.*)\\n\`\`\`/.exec(messages.at(-1).details.body)?.[1];
 assert(command,messages.at(-1).details.body);
 const result=spawnSync('sh',['-c',command],{encoding:'utf8'});
 assert.equal(result.status,0,result.stderr); assert.equal(result.stdout.trim(),'selected log');
 assert.deepEqual(read().calls.at(-1).args,expectedArgs);
}
// Reload and session switches start the next instance without a status.
await hooks.get('session_shutdown')({reason:'reload'},ctx);
assert.deepEqual(statuses.at(-1),['pi-babysit',undefined]);
assert.equal(statuses.length,3);
`);
	try {
		const result = spawnSync(process.execPath, [script], {
			cwd: import.meta.dir,
			env: { ...process.env, HOME: dir, PI_BABYSIT_CLI: cli, PI_BABYSIT_DIR: root, PI_BABYSIT_RETENTION_DAYS: "0", PI_BABYSIT_STATUS_INTERVAL: "1h", FAKE_LOG_STATE: state },
			encoding: "utf8", timeout: 20_000,
		});
		expect(result.status, result.stdout + result.stderr).toBe(0);
	} finally { rmSync(dir, { recursive: true, force: true }); }
}, 30_000);
