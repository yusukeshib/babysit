import { expect, test } from "bun:test";
import { mkdtempSync, mkdirSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";

test("widget icons copy log commands without executing logs or touching the editor", () => {
	const dir = mkdtempSync(path.join(tmpdir(), "pi copy ' test-"));
	const root = path.join(dir, "session root");
	const cli = path.join(dir, "babysit ' cli");
	const state = path.join(dir, "state.json");
	mkdirSync(path.join(root, "meta"), { recursive: true });
	const localId = "process'quoted";
	const agentId = "local-agent";
	const remoteId = "remote-process";
	for (const [id, meta] of [
		[localId, { kind: "process", description: "Build locally", namespace: "pi/session-root" }],
		[agentId, { kind: "subagent", task: "Legacy agent task", namespace: "pi/session-root" }],
		[remoteId, { kind: "process", description: "Remote build", host: "user@server", namespace: "pi/session-root", babysitId: "remote-it's" }],
	] as const) writeFileSync(path.join(root, "meta", `${id}.json`), JSON.stringify(meta));
	// The subagent's raw RPC log exists on disk; status comes from the fake registry.
	for (const id of [localId, agentId]) {
		const sessionDir = path.join(root, "sessions", id);
		mkdirSync(sessionDir, { recursive: true });
		writeFileSync(path.join(sessionDir, "meta.json"), JSON.stringify({ id, cmd: ["x"], babysit_pid: process.pid, started_at: new Date().toISOString() }));
		writeFileSync(path.join(sessionDir, "status.json"), JSON.stringify({ state: "running", child_pid: null, exit_code: null, last_change: new Date().toISOString() }));
	}
	writeFileSync(path.join(root, "sessions", agentId, "output.log"), "");
	writeFileSync(state, JSON.stringify({ calls: [] }));
	writeFileSync(cli, `#!/usr/bin/env bun
import fs from 'node:fs';
const file=process.env.FAKE_LOG_STATE;
const state=JSON.parse(fs.readFileSync(file,'utf8'));
const args=process.argv.slice(2);
// Atomic: concurrent fake calls must never read a half-written state.
const save=()=>{const tmp=file+'.'+process.pid+'.tmp'; fs.writeFileSync(tmp,JSON.stringify(state)); fs.renameSync(tmp,file);};
state.calls.push({args,root:process.env.BABYSIT_DIR});
save();
if(args[0]==='--version') console.log('babysit 0.16.0');
else if(args.includes('run')) {const id=args[args.indexOf('--id')+1]; state.launched=[...(state.launched??[]),id]; save(); console.log(JSON.stringify({id}));}
else if(args.includes('events')) {const emit=v=>console.log(JSON.stringify(v)); emit({type:'hello',protocol:1}); emit({type:'snapshot',sessions:args.includes('--host')?[{id:"remote-it's",state:'running'}]:[{id:${JSON.stringify(localId)},state:'running'},{id:${JSON.stringify(agentId)},state:'running'}]}); const rl=(await import('node:readline')).createInterface({input:process.stdin}); rl.on('line',line=>{if(!args.includes('--host')) for(const id of JSON.parse(fs.readFileSync(file,'utf8')).launched??[]) emit({type:'changed',session:{id,state:'running'}}); emit({type:'synced',sync:JSON.parse(line).sync});}); await new Promise(r=>rl.on('close',r));}
else if(args.includes('list')) console.log(JSON.stringify(args.includes('--host')?[{id:"worker'quoted",state:'running'}]:[{id:${JSON.stringify(localId)},state:'running'},{id:${JSON.stringify(agentId)},state:'running'}]));
else if(args.includes('log')&&args.includes('--json')) console.log(JSON.stringify({text:'',offset:0,done:false}));
else if(args.includes('log')&&args.includes('--follow')) {}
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
const host=await import(${JSON.stringify(import.meta.resolve("@earendil-works/pi-coding-agent"))});
let clipboard=[], rejectCopy=false;
mock.module(${JSON.stringify(import.meta.resolve("@earendil-works/pi-coding-agent"))},()=>({...host,copyToClipboard:async text=>{if(rejectCopy)throw new Error('clipboard denied');clipboard.push(text);}}));
const {default:extension}=await import(${JSON.stringify(path.join(import.meta.dir, "index.ts"))});
const commands=new Map(), tools=new Map(), messages=[];
extension({registerTool:t=>tools.set(t.name,t),on(){},registerMessageRenderer(){},registerCommand:(n,c)=>commands.set(n,c),getActiveTools:()=>[],getThinkingLevel:()=> 'low',sendMessage:m=>messages.push(m)});
const read=()=>JSON.parse(fs.readFileSync(process.env.FAKE_LOG_STATE,'utf8'));
let widget, widgetUpdates=0, editorEdits=0, notices=[], selected, renderRequests=0;
const ctx={hasUI:true,mode:'tui',cwd:${JSON.stringify(import.meta.dir)},ui:{setWidget:(_name,value)=>{widgetUpdates++;widget=typeof value==='function'?value({requestRender(){renderRequests++;}}):value;},setEditorText:()=>editorEdits++,notify:(text,kind)=>notices.push({text,kind}),theme:{fg:(_,s)=>s,bg:(_,s)=>s,bold:s=>s},select:async(_title,labels)=>labels.find(label=>label.includes(selected))},sessionManager:{getSessionId:()=> 'copy-test',getSessionFile:()=>undefined}};
const refresh=async()=>{const result=await tools.get('babysit_run').execute('test',{description:'Refresh widget fixture',name:'fixture',command:'true',continueAfterStart:true},undefined,undefined,ctx);assert(!result.isError,JSON.stringify(result));};
assert(!commands.has('babysit-log'));
// Only a subagent's RPC event stream is read (for its progress); process logs never are.
const logCalls=()=>read().calls.filter(c=>c.args.includes('log')&&!(c.args.includes('--raw')&&c.args[c.args.indexOf('-s')+1]===${JSON.stringify(agentId)}));
await refresh();
assert.equal(logCalls().length,0,'refresh must not read process logs');
const click=async id=>{
 const lines=widget.render(200), y=lines.findIndex(line=>line.includes(id));
 assert(y>=0,id+' not in widget'); assert(/[⧉✓!]$/.test(lines[y]));
 const event={type:'press',button:'left',x:199,y,width:200,height:lines.length,shift:false,alt:false,ctrl:false};
 assert(widget.handleMouse(event).handled);
 assert(widget.render(200)[y].endsWith('…'),'copy must show immediate pending feedback');
 widget.handleMouse({...event,type:'release'}); widget.handleMouse({...event,type:'click'});
 await new Promise(resolve=>setImmediate(resolve));
};
for(const [id,expectedArgs] of [
 [${JSON.stringify(localId)},['log','-s',${JSON.stringify(localId)}]],
 [${JSON.stringify(agentId)},['log','-s',${JSON.stringify(agentId)},'--raw','--follow']],
 // The copied command names the session's babysit id on its host.
 [${JSON.stringify(remoteId)},['--host','user@server','log','-s',"remote-it's"]],
]) {
 const previousLogCalls=logCalls().length, previousCopies=clipboard.length;
 await click(id);
 assert.equal(clipboard.length,previousCopies+1);
 assert.equal(logCalls().length,previousLogCalls,'copy must not execute logs');
 assert(widget.render(200).find(line=>line.includes(id)).endsWith('✓'),'successful copy must show a checkmark');
 const command=clipboard.at(-1);
 if(id===${JSON.stringify(agentId)}){
  // A subagent's raw RPC event stream is piped into pi-tail, on every host.
  assert(command.endsWith(' --raw --follow | pi-tail'),command);
  const result=spawnSync('sh',['-c',command.slice(0,-' | pi-tail'.length)],{encoding:'utf8'});
  assert.equal(result.status,0,result.stderr);
  const call=read().calls.at(-1); assert.deepEqual(call.args,expectedArgs);
  continue;
 }
 const result=spawnSync('sh',['-c',command],{encoding:'utf8'});
 assert.equal(result.status,0,result.stderr); assert.equal(result.stdout.trim(),'selected log');
 const call=read().calls.at(-1); assert.deepEqual(call.args,expectedArgs);
}
assert.equal(editorEdits,0); assert(renderRequests>=6);
await click(${JSON.stringify(localId)}); const originalWidget=widget; await refresh(); assert.equal(widget,originalWidget,'poll refresh must preserve feedback state'); assert(widget.render(200).find(line=>line.includes(${JSON.stringify(localId)})).endsWith('✓'));
rejectCopy=true; const previousCopies=clipboard.length; await click(${JSON.stringify(localId)});
assert.equal(clipboard.length,previousCopies); assert(widget.render(200).find(line=>line.includes(${JSON.stringify(localId)})).endsWith('!')); assert.equal(editorEdits,0);
// The existing keyboard picker exposes the same command for manual copying.
for(const [id,expected] of [[${JSON.stringify(localId)},clipboard[0]],[${JSON.stringify(remoteId)},clipboard[2]]]) {
 selected=id; await commands.get('babysit').handler('',ctx); assert(messages.at(-1).details.body.includes(expected));
}
originalWidget.dispose();
const previousWidgetUpdates=widgetUpdates;
ctx.mode='rpc';
for(let i=0;i<2;i++) {
 await refresh();
 assert.equal(widgetUpdates,previousWidgetUpdates,'RPC must not publish widget updates');
 assert.equal(widget,originalWidget);
}
`);
	try {
		const result = spawnSync(process.execPath, [script], {
			cwd: import.meta.dir,
			env: { ...process.env, PI_BABYSIT_CLI: cli, PI_BABYSIT_DIR: root, FAKE_LOG_STATE: state, PI_BABYSIT_QUICK_GRACE: "100ms" },
			encoding: "utf8", timeout: 15_000,
		});
		expect(result.status, result.stdout + result.stderr).toBe(0);
	} finally { rmSync(dir, { recursive: true, force: true }); }
}, 30_000);
