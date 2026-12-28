import { test, expect } from "bun:test";
import { mkdtempSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";

// Isolate the extension's module-level CLI/root state from the real local tests.
test("remote processes route by persisted identity and never track unconfirmed launches", () => {
 const dir = mkdtempSync(path.join(tmpdir(), "pi-remote-test-"));
 const fake = path.join(dir, "babysit");
 writeFileSync(fake, `#!/usr/bin/env bun
import fs from 'node:fs';
const args = process.argv.slice(2); const file = process.env.FAKE_STATE;
const lock=file+'.lock'; for(;;) {try {fs.mkdirSync(lock);break;} catch {Atomics.wait(new Int32Array(new SharedArrayBuffer(4)),0,0,5);}}
const state = JSON.parse(fs.readFileSync(file, 'utf8'));
state.calls.push({args:[...args], cwd:process.cwd(), env:process.env.PI_SESSION_FILE});
const save=()=>{fs.writeFileSync(file+'.tmp',JSON.stringify(state));fs.renameSync(file+'.tmp',file);fs.rmdirSync(lock);};
let host='local'; if(args[0]==='--host') {host=args[1]; args.splice(0,2);}
if(args[0]==='--dir') args.splice(0,2);
const command=args[0]; const id=args[args.indexOf('-s')+1];
if(command==='events' && host==='local' && state.localBroken){console.error('cannot read babysit registry'); save(); process.exit(1);}
if(command==='events' && !state.offline){
 save();
 const emit = value => console.log(JSON.stringify(value));
 const snapshot = () => Object.values(JSON.parse(fs.readFileSync(file,'utf8')).sessions[host] ?? {});
 emit({type:'hello',protocol:1}); emit({type:'snapshot',sessions:snapshot()});
 const rl=(await import('node:readline')).createInterface({input:process.stdin});
 rl.on('line',line=>{if(JSON.parse(fs.readFileSync(file,'utf8')).offline){console.error('SSH unavailable');process.exit(255);} for(const session of snapshot()) emit({type:'changed',session}); emit({type:'synced',sync:JSON.parse(line).sync});});
 await new Promise(resolve=>rl.on('close',resolve)); process.exit(0);
}
if(command==='--version') console.log('babysit 0.16.0');
else if(state.offline && host!=='local') {console.error('SSH unavailable'); save(); process.exit(255);}
else if(command==='list') {if(host==='local') {console.error('local status must be read from disk');save();process.exit(1);} console.log(JSON.stringify(Object.values(state.sessions[host]??{})));}
else if(command==='run') {const rid=args[args.indexOf('--id')+1]; if(rid.length>64 || !/^[A-Za-z0-9_.-]+$/.test(rid)) {console.error('session id too long or invalid (max 64)');save();process.exit(1);} (state.sessions[host]??={})[rid]={id:rid,state:'running',alive:true}; if(state.failLaunch) {console.error('lost launch reply'); save(); process.exit(255);} console.log(state.malformed?'not json':JSON.stringify({id:rid}));}
else if(command==='wait') {if(state.hangWait) {save(); const {spawn}=await import('node:child_process'); const transport=spawn('sleep',['30'],{stdio:'inherit'}); fs.writeFileSync(file+'.grandchild',String(transport.pid)); setInterval(()=>{},1000); await new Promise(()=>{});} if(state.finish) Object.assign(state.sessions[host][id],{state:'exited',exit_code:0}); else {save();process.exit(124);}}
else if(command==='kill') {if(!state.sessions[host]?.[id]) {console.error('error: session not found: '+id);save();process.exit(1);} if(!state.unconfirmed) Object.assign(state.sessions[host][id],{state:'killed',alive:false}); console.log(JSON.stringify({killed:true,confirmed:!state.unconfirmed}));}
else if(command==='log') {if(state.logFail) {console.error('log unavailable');save();process.exit(1);} if(args.includes('--json')) {if(args.includes('--timestamps')&&state.noTimestamps) {console.error("error: unexpected argument '--timestamps' found");save();process.exit(2);} const text=state.logText??'remote output'; const since=Number(args[args.indexOf('--since')+1]); const out={text:text.slice(since),offset:text.length,done:state.sessions[host][id].state!=='running'}; if(args.includes('--timestamps')) {let at=0; out.timestamps=text.split(/(?<=\\n)/).flatMap((line,i)=>{const s=at; at+=line.length; const b=Math.max(s,since), e=Math.min(at,text.length); return line&&e>b?[[b,e-b,1000+i]]:[];});} console.log(JSON.stringify(out));} else console.log(args.some(a=>a.startsWith('--grep'))?'matching output':(state.logText??'remote output'));}
else if(command==='screenshot') console.log('remote screen');
else if(command==='status') {const row=state.sessions[host]?.[id]; if(!row) {console.error('Error: no session matching '+id);save();process.exit(1);} console.log(JSON.stringify({session:id,status:row}));}
else if(command==='expect') console.log('matched');
else if(command==='send'||command==='key') console.log('{}');
else {console.error('unexpected '+args.join(' ')); save();process.exit(1);}
save();
`, { mode: 0o755 });
 const state = path.join(dir, "state.json");
 writeFileSync(state, JSON.stringify({ sessions: { alpha: { manual: { id: "manual", state: "running" } } }, calls: [] }));
 const script = path.join(dir, "scenario.ts");
 writeFileSync(script, `
import assert from 'node:assert/strict';
import fs from 'node:fs';
import * as fsNamespace from 'node:fs';
import {spyOn} from 'bun:test';
import extension, {gcBabysitRoots,validateProcessHost} from ${JSON.stringify(path.join(import.meta.dir, "index.ts"))};
const tools=new Map(); const hooks=new Map(); const messages=[];
extension({registerTool:t=>tools.set(t.name,t),on:(n,h)=>hooks.set(n,h),getActiveTools:()=>[],getThinkingLevel:()=> 'low',sendMessage:m=>messages.push(m)});
let widget; const shown=()=>widget?.render(200).join("\\n"); let inputHooks=0;
const ctx={hasUI:true,mode:'tui',ui:{setStatus(){assert.fail("the session list is a widget")},setWidget(_key,factory){widget=factory?.({requestRender(){}},{fg:(_,s)=>s});},onTerminalInput(){inputHooks++;},theme:{fg:(_,s)=>s,bg:(_,s)=>s,bold:s=>s}},cwd:'/local/does-not-exist',isIdle:()=>true, sessionManager:{getSessionId:()=> 'fake',getSessionFile:()=> '/local/pi-session.jsonl'},model:{provider:'test',id:'test'}};
const call=async(name,args,signal)=>{args={description:'Verify remote '+name+' behavior',...args}; try {return await tools.get('babysit_'+name).execute('call',args,signal,undefined,ctx);} catch(e){return {isError:true,content:[{text:e.message}],details:{}};}};
const read=()=>JSON.parse(fs.readFileSync(process.env.FAKE_STATE,'utf8'));
const set=(values)=>fs.writeFileSync(process.env.FAKE_STATE,JSON.stringify({...read(),...values}));
const meta=id=>JSON.parse(fs.readFileSync(process.env.PI_BABYSIT_DIR+'/meta/'+id+'.json','utf8'));
const launch0=()=>read().calls.find(c=>c.args.includes('run'));
for(const profile of [undefined,'subagent']) for(const description of [undefined,null,3,'',' \\t\\n ']) {const before=read().calls.length; const invalid=await call('run',{host:'alpha',profile,command:profile?undefined:'touch must-not-exist',task:profile?'Do not call a model':undefined,description}); assert(invalid.isError); assert(/description/i.test(invalid.content[0].text),JSON.stringify(invalid)); assert.equal(read().calls.length,before,'invalid descriptions must not invoke the CLI');}
for(const name of ['check','send','wait','kill']) for(const description of [undefined,null,3,false,{},[],'',' \\t\\n ']) {const before=JSON.stringify(read()); const invalid=await call(name,{id:'must-not-exist',text:'must-not-send',description}); assert(invalid.isError); assert(/description/i.test(invalid.content[0].text),JSON.stringify(invalid)); assert.equal(JSON.stringify(read()),before,name+' invoked the CLI');}
let a=await call('run',{host:'alpha',name:'same',description:'  Inspect remote directory  ',command:'pwd',cwd:"/remote/a'b",pty:false,continueAfterStart:true});
assert(!a.isError,JSON.stringify(a)); const id=a.details.id; const m=meta(id); assert.equal(m.description,'Inspect remote directory'); assert.equal(a.details.description,'Inspect remote directory'); assert.equal(m.host,'alpha'); assert.equal(m.parent,'pi-test'); assert.equal(m.namespace,undefined); assert(!launch0().args.includes('--namespace')); assert(m.babysitId.startsWith('same-'));
let s=read(); let launch=s.calls.find(c=>c.args.includes('run')); assert(launch.args.includes('--host')); assert(launch.args.includes('--no-tty')); assert.equal(launch.cwd,${JSON.stringify(import.meta.dir)}); const cmd=launch.args.at(-1); assert.equal(cmd,'pwd'); assert.equal(launch.args[launch.args.indexOf('--cwd')+1],"/remote/a'b"); assert(!launch.args.some(arg=>arg.startsWith('PI_SESSION_FILE=')));
assert.equal(launch.args[launch.args.indexOf('--timeout')+1],'60s','remote commands need the default execution deadline too');
let b=await call('run',{host:'beta',name:'very-long-process-name-'.repeat(6),command:'echo second',continueAfterStart:true}); assert(!b.isError,JSON.stringify(b)); assert(b.details.id.length<=64); assert.notEqual(b.details.id,id); assert.equal(meta(b.details.id).parent,'pi-test'); assert(meta(b.details.id).babysitId.length<=64); assert(!read().calls.filter(c=>c.args.includes('run')).at(-1).args.at(-1).includes('cd '));
let check=await call('check',{id,screen:true}); assert(check.content[0].text.includes('remote screen')); assert(check.content[0].text.includes('host=alpha'));
const sent=await call('send',{id,text:'hello'}); assert(!sent.isError,JSON.stringify(sent)); const keyed=await call('send',{id,keys:['Enter']}); assert(!keyed.isError,JSON.stringify(keyed));
check=await call('check',{id,pattern:'output'}); assert(check.content[0].text.includes('matching output')); assert(read().calls.some(c=>c.args.some(a=>a.startsWith('--grep='))));
const list=await call('check',{state:'all'}); assert(!list.content[0].text.includes('manual')); assert(list.content[0].text.includes(id));
set({offline:true}); const unknown=await call('check',{id}); assert(unknown.isError); assert(unknown.content[0].text.includes('alpha'));
const wait=await call('wait',{id,timeout:'1s'}); assert(wait.isError); assert(!meta(id).waitCompletionClaimed); assert(!meta(id).notified);
const kill=await call('kill',{id}); assert(kill.isError); assert(!meta(id).killNotificationSuppressed);
let localList=await call('check',{state:'all'}); assert(!localList.isError); assert(localList.content[0].text.includes('SSH unavailable')); assert.equal(messages.length,0);
set({offline:false,unconfirmed:true}); assert((await call('kill',{id})).isError); assert(!meta(id).killNotificationSuppressed);
set({unconfirmed:false,logFail:true}); assert((await call('check',{id})).isError);
set({logFail:false,finish:true}); const done=await call('wait',{id,timeout:'1s',expect:'ready'}); assert(!done.isError);
const exited=await call('wait',{id,timeout:'1s'}); assert(!exited.isError,JSON.stringify(exited)); assert(exited.content[0].text.includes('remote output')); assert.equal(meta(id).remoteTerminalState,'exited');
assert(!(await call('kill',{id:b.details.id})).isError);
set({failLaunch:true,finish:false}); const failed=await call('run',{host:'alpha',name:'lost-launch',command:'sleep 10',continueAfterStart:true}); assert(!failed.isError,JSON.stringify(failed)); assert(fs.existsSync(process.env.PI_BABYSIT_DIR+'/meta/lost-launch.json')); assert(!(await call('kill',{id:'lost-launch'})).isError);
set({failLaunch:false}); const tracked=await call('run',{host:'alpha',name:'uncertain',command:'sleep 10',continueAfterStart:true}); assert(!tracked.isError,JSON.stringify(tracked)); assert.equal(meta('uncertain').parent,'pi-test'); assert(!(await call('check',{id:'uncertain'})).isError);
set({failLaunch:false}); const cancelled=await call('run',{host:'alpha',name:'cancel',command:'sleep 10',foreground:true},AbortSignal.abort()); assert(cancelled.isError); assert.equal(meta('cancel').remoteTerminalState,'killed');
// Cancelling a live remote wait must not block on the SSH transport process
// that inherited the CLI's pipes, and must not leave that transport behind.
set({hangWait:true}); const controller=new AbortController(); const hangStarted=Date.now(); setTimeout(()=>controller.abort(),500); const hung=await call('run',{host:'alpha',name:'hung',command:'sleep 10',foreground:true},controller.signal); const hangElapsed=Date.now()-hangStarted; set({hangWait:false}); assert(hung.isError); assert(hangElapsed<5000,'remote cancellation blocked for '+hangElapsed+'ms'); assert(hung.content[0].text.includes('cleanup confirmed'),JSON.stringify(hung)); assert.equal(meta('hung').remoteTerminalState,'killed'); const transportPid=Number(fs.readFileSync(process.env.FAKE_STATE+'.grandchild','utf8')); let transportAlive=true; for(let i=0;i<20&&transportAlive;i++){try{process.kill(transportPid,0);await new Promise(r=>setTimeout(r,50));}catch{transportAlive=false;}} assert(!transportAlive,'remote transport survived cancellation');
const detached=await call('run',{host:'alpha',name:'detached',command:'sleep 10',foreground:true,lifecycle:'detached'},AbortSignal.abort()); assert(detached.isError); assert(!meta('detached').remoteTerminalState); assert(!(await call('kill',{id:'detached'})).isError);
set({unconfirmed:true}); const unverified=await call('run',{host:'alpha',name:'unverified',command:'sleep 10',foreground:true},AbortSignal.abort()); assert(unverified.isError); assert(unverified.content[0].text.includes('could not be verified')); assert(!meta('unverified').killNotificationSuppressed); set({unconfirmed:false}); assert(!(await call('kill',{id:'unverified'})).isError);
set({malformed:true}); const malformed=await call('run',{host:'alpha',name:'malformed',command:'true',continueAfterStart:true}); assert(malformed.isError); assert(!fs.existsSync(process.env.PI_BABYSIT_DIR+'/meta/malformed.json')); set({malformed:false});
// A tracked worker that a reachable host does not list (never started) can be
// dismissed with kill instead of staying "running · status unknown" forever.
const writeMetaFile=(id,value)=>fs.writeFileSync(process.env.PI_BABYSIT_DIR+'/meta/'+id+'.json',JSON.stringify(value));
writeMetaFile('ghost',{kind:'process',host:'alpha',namespace:'pi/root',babysitId:'ghost-000000',name:'ghost',notified:false,startedAt:Date.now()-60000});
const statSpy=spyOn(fsNamespace,'statSync');
const ghostCheck=await call('check',{id:'ghost'}); assert(!ghostCheck.isError,JSON.stringify(ghostCheck));
const checkedMetadata=statSpy.mock.calls.map(([file])=>String(file)).filter(file=>file.includes('/meta/')&&file.endsWith('.json'));
statSpy.mockRestore();
assert(checkedMetadata.length>0,'expected to observe metadata stats');
assert(checkedMetadata.every(file=>file.endsWith('/ghost.json')),JSON.stringify(checkedMetadata));
assert.equal(meta('ghost').remoteTerminalState,'dead');
const ghostKill=await call('kill',{id:'ghost'}); assert(!ghostKill.isError,JSON.stringify(ghostKill)); assert(ghostKill.content[0].text.includes('nothing left to kill'),JSON.stringify(ghostKill)); assert(ghostKill.content[0].text.includes("not in the babysit registry on alpha")); assert(meta('ghost').killNotificationSuppressed);
// Status refreshes are passive: no log commands or input hooks.
const logReads=()=>read().calls.filter(c=>c.args.includes('log')).length;
const beforeStatus=logReads();
const passive=await call('run',{host:'alpha',name:'passive-list',description:'Check passive remote list',command:'sleep 10',continueAfterStart:true}); assert(!passive.isError,JSON.stringify(passive));
assert.equal(logReads(),beforeStatus); assert.equal(inputHooks,0); assert(shown()?.includes('Check passive remote'),shown());
assert(!(await call('kill',{id:'passive-list'})).isError); assert.equal(logReads(),beforeStatus); assert(!(shown()??"").includes('Check passive remote'),shown());
// A restarted remote session clears its previously persisted terminal state.
const finalRemoteId=meta('passive-list').babysitId; const restarted=read(); Object.assign(restarted.sessions.alpha[finalRemoteId],{state:'running',alive:true,exit_code:null}); fs.writeFileSync(process.env.FAKE_STATE,JSON.stringify(restarted)); assert(!(await call('check',{id:'passive-list'})).isError); assert.equal(meta('passive-list').remoteTerminalState,undefined); assert(!(await call('kill',{id:'passive-list'})).isError);
// Legacy metadata without a description remains readable.
const legacy=meta(id); delete legacy.description; fs.writeFileSync(process.env.PI_BABYSIT_DIR+'/meta/'+id+'.json',JSON.stringify(legacy)); assert(!(await call('check',{id})).isError);
const bad=await call('run',{host:'--help',command:'true'}); assert(bad.isError); const sub=await call('run',{host:'alpha',profile:'subagent',task:'x',description:'Start a remote subagent'}); assert(sub.isError&&!JSON.stringify(sub).includes('not supported'),JSON.stringify(sub));
// session_start records the babysit session this pi runs as; gc keeps a root for the sessions started there.
fs.writeFileSync(process.env.PI_BABYSIT_DIR+'/babysit-session.json',JSON.stringify({babysitSessionId:'pi-test'}));
const gc=gcBabysitRoots({rootBase:${JSON.stringify(dir)},currentRoot:'none',olderThanMs:0,dryRun:false,now:Date.now()+100000}); assert(fs.existsSync(process.env.PI_BABYSIT_DIR)); assert(gc.skippedLive.includes('root'));
const terminalRoot=${JSON.stringify(dir)}+'/terminal'; fs.mkdirSync(terminalRoot+'/meta',{recursive:true}); fs.writeFileSync(terminalRoot+'/meta/x.json',JSON.stringify({kind:'process',host:'alpha',remoteId:'owned',remoteTerminalState:'exited'})); assert(gcBabysitRoots({rootBase:${JSON.stringify(dir)},currentRoot:'none',olderThanMs:0,dryRun:false,now:Date.now()+100000}).deleted.includes('terminal'));
assert.throws(()=>validateProcessHost('host name')); validateProcessHost('user@host'); validateProcessHost('ts://yusuke-t4'); assert.throws(()=>validateProcessHost('ts://a b'));
assert(!read().calls.some(c=>c.args.includes('-s')&&c.args[c.args.indexOf('-s')+1]==='manual'));
// Reconnect through session_start with persisted metadata, then prove an SSH
// outage cannot notify and a recovered terminal observation can notify once.
const uncertainId=meta('uncertain').babysitId; const root=process.env.PI_BABYSIT_DIR; fs.mkdirSync(root+'/fake',{recursive:true}); fs.renameSync(root+'/meta',root+'/fake/meta');
ctx.ui.notify=()=>{}; set({offline:true}); await hooks.get('session_start')({},ctx);
await new Promise(r=>setTimeout(r,5500)); assert.equal(messages.length,0);
const recovered=read(); recovered.offline=false; Object.assign(recovered.sessions.alpha[uncertainId],{state:'exited',exit_code:0}); fs.writeFileSync(process.env.FAKE_STATE,JSON.stringify(recovered));
await new Promise(r=>setTimeout(r,8200)); assert.equal(messages.length,1,JSON.stringify(messages)); assert(JSON.stringify(messages).includes('uncertain')); assert(JSON.stringify(messages).includes('alpha'));
await hooks.get('session_shutdown')({reason:'reload'});
// A failed local registry must not skip reachable tracked remote cleanup.
// Only an unbounded worker is terminated on quit by default.
set({finish:false}); const shutdown=await call('run',{host:'beta',name:'shutdown-remote',command:'sleep 10',timeout:'none',continueAfterStart:true}); assert(!shutdown.isError,JSON.stringify(shutdown)); const shutdownMeta=JSON.parse(fs.readFileSync(root+'/fake/meta/shutdown-remote.json','utf8')); set({localBroken:true}); const cleanupErrors=[]; const originalError=console.error; console.error=(...args)=>cleanupErrors.push(args.join(' ')); try {await hooks.get('session_shutdown')({reason:'quit'});} finally {console.error=originalError;}
assert.equal(read().sessions.beta[shutdownMeta.babysitId].state,'killed'); assert(cleanupErrors.some(text=>text.includes('Babysit shutdown cleanup unknown on this machine')&&text.includes('cannot read babysit registry')),JSON.stringify(cleanupErrors)); assert(!read().calls.some(c=>c.args.includes('-s')&&c.args[c.args.indexOf('-s')+1]==='manual')); console.log('remote scenarios passed');
`);
 try {
  const result = spawnSync(process.execPath, [script], { cwd: import.meta.dir, env: { ...process.env, BABYSIT_SESSION_ID: "pi-test", PI_BABYSIT_CLI: fake, PI_BABYSIT_DIR: path.join(dir, "root"), FAKE_STATE: state }, encoding: "utf8", timeout: 60_000 });
  expect(result.status, result.stdout + result.stderr).toBe(0);
  expect(result.stdout).toContain("remote scenarios passed");
 } finally { rmSync(dir, { recursive: true, force: true }); }
}, 30_000);
