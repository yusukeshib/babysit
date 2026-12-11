import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";

// The tool description becomes the babysit session title through a best-effort
// `babysit title` call after a confirmed launch. Hosts are scripted: alpha
// supports titles, beta runs an older babysit without the command, gamma fails
// for another reason.
test("launches set the description as the session title, best effort and cached per host", () => {
	const dir = mkdtempSync(path.join(tmpdir(), "pi-title-test-"));
	const fake = path.join(dir, "babysit");
	writeFileSync(fake, `#!/usr/bin/env bun
import fs from 'node:fs';
const args = process.argv.slice(2); const file = process.env.FAKE_STATE;
const lock=file+'.lock'; for(;;) {try {fs.mkdirSync(lock);break;} catch {Atomics.wait(new Int32Array(new SharedArrayBuffer(4)),0,0,5);}}
const state = JSON.parse(fs.readFileSync(file, 'utf8'));
state.calls.push([...args]);
const save=()=>{fs.writeFileSync(file+'.tmp',JSON.stringify(state));fs.renameSync(file+'.tmp',file);fs.rmdirSync(lock);};
const exit=(code,err)=>{if(err) console.error(err); save(); process.exit(code);};
let host='local'; if(args[0]==='--host') {host=args[1]; args.splice(0,2);}
const command=args[0];
if(command==='events'){
 save();
 const emit = value => console.log(JSON.stringify(value));
 const snapshot = () => Object.values(JSON.parse(fs.readFileSync(file,'utf8')).sessions[host] ?? {});
 emit({type:'hello',protocol:1}); emit({type:'snapshot',sessions:snapshot()});
 const rl=(await import('node:readline')).createInterface({input:process.stdin});
 rl.on('line',line=>{for(const session of snapshot()) emit({type:'changed',session}); emit({type:'synced',sync:JSON.parse(line).sync});});
 await new Promise(resolve=>rl.on('close',resolve)); process.exit(0);
}
if(command==='--version') console.log('babysit 0.16.0');
else if(command==='run') {const rid=args[args.indexOf('--id')+1]; if(state.failRun) exit(1,'disk full'); (state.sessions[host]??={})[rid]={id:rid,state:'running',alive:true}; console.log(JSON.stringify({id:rid}));}
else if(command==='title') {if(host==='beta') exit(2,"error: unrecognized subcommand 'title'"); if(host==='gamma') exit(1,'connection reset'); console.log('{}');}
else if(command==='kill') {const id=args[args.indexOf('-s')+1]; if(state.sessions[host]?.[id]) Object.assign(state.sessions[host][id],{state:'killed',alive:false}); console.log(JSON.stringify({killed:true,confirmed:true}));}
else exit(1,'unsupported in this fake: '+args.join(' '));
save();
`, { mode: 0o755 });
	const state = path.join(dir, "state.json");
	writeFileSync(state, JSON.stringify({ sessions: {}, calls: [] }));
	const script = path.join(dir, "scenario.ts");
	writeFileSync(script, `
import assert from 'node:assert/strict';
import fs from 'node:fs';
import extension from ${JSON.stringify(path.join(import.meta.dir, "index.ts"))};
const tools=new Map(); const hooks=new Map();
extension({registerTool:t=>tools.set(t.name,t),on:(n,h)=>hooks.set(n,h),registerCommand(){},registerMessageRenderer(){},getActiveTools:()=>[],getThinkingLevel:()=> 'low',sendMessage(){}});
const ctx={hasUI:true,mode:'tui',cwd:'/local/does-not-exist',isIdle:()=>true,sessionManager:{getSessionId:()=> 'fake',getSessionFile:()=> undefined},model:{provider:'test',id:'test'},ui:{setStatus(){},onTerminalInput(){},theme:{fg:(_,s)=>s,bg:(_,s)=>s,bold:s=>s}}};
const call=(args)=>tools.get('babysit_run').execute('call',args,undefined,undefined,ctx);
const calls=()=>JSON.parse(fs.readFileSync(process.env.FAKE_STATE,'utf8')).calls;
const titles=host=>calls().filter(c=>c[0]==='--host'&&c[1]===host&&c[2]==='title');
const launchId=()=>{const run=calls().filter(c=>c.includes('run')).at(-1); return run[run.indexOf('--id')+1];};
const settle=()=>new Promise(r=>setTimeout(r,700));
const eventually=async(check)=>{for(let i=0;i<100;i++){if(check()) return; await new Promise(r=>setTimeout(r,50));} assert(check());};
const proc=(host,description)=>call({host,description,command:'sleep 10',continueAfterStart:true});

// Process launch: the trimmed description, after --, so a leading dash is safe.
let r=await proc('alpha','  -Leading dash title  '); assert(!r.isError,JSON.stringify(r));
let id=launchId(); assert(!calls().find(c=>c.includes('run')).includes('--title'));
await eventually(()=>titles('alpha').length===1);
assert.deepEqual(titles('alpha')[0],['--host','alpha','title','-s',id,'--','-Leading dash title']);

// Subagent launch sets its title too, whatever happens after the launch.
const sub=await call({host:'alpha',profile:'subagent',task:'Do nothing',description:'Review the parser'}).catch(e=>e);
const subId=launchId(); assert.notEqual(subId,id,String(sub?.message??JSON.stringify(sub)));
await eventually(()=>titles('alpha').length===2);
assert.deepEqual(titles('alpha')[1],['--host','alpha','title','-s',subId,'--','Review the parser']);

// Older babysit: the failure is swallowed and remembered for that host only.
r=await proc('beta','First on old host'); assert(!r.isError,JSON.stringify(r));
await eventually(()=>titles('beta').length===1);
r=await proc('beta','Second on old host'); assert(!r.isError,JSON.stringify(r)); await settle();
assert.equal(titles('beta').length,1,'a host without titles must not be asked again');

// Other failures are swallowed without caching.
r=await proc('gamma','First flaky'); assert(!r.isError,JSON.stringify(r));
await eventually(()=>titles('gamma').length===1);
r=await proc('gamma','Second flaky'); assert(!r.isError,JSON.stringify(r));
await eventually(()=>titles('gamma').length===2);

// A failed launch sets no title.
const before=calls().filter(c=>c.includes('title')).length;
const contents=JSON.parse(fs.readFileSync(process.env.FAKE_STATE,'utf8')); contents.failRun=true; fs.writeFileSync(process.env.FAKE_STATE,JSON.stringify(contents));
r=await proc('alpha','Never launched'); assert(r.isError); await settle();
assert.equal(calls().filter(c=>c.includes('title')).length,before);
console.log('title scenarios passed');
process.exit(0);
`);
	try {
		const result = spawnSync(process.execPath, [script], { cwd: import.meta.dir, env: { ...process.env, PI_BABYSIT_CLI: fake, PI_BABYSIT_DIR: path.join(dir, "root"), FAKE_STATE: state, PI_BABYSIT_VIEW_CMD: "", PI_BABYSIT_INTERNAL_SUBAGENT_DEPTH: "0", PI_BABYSIT_INTERNAL_SUBAGENT_MAX_DEPTH: "1" }, encoding: "utf8", timeout: 60_000 });
		expect(result.status, result.stdout + result.stderr).toBe(0);
		expect(result.stdout).toContain("title scenarios passed");
	} finally { rmSync(dir, { recursive: true, force: true }); }
}, 70_000);

// Local launches use the real babysit; a babysit without `title` must not
// affect them, and the host is not asked again.
test("local launches send one title call and keep working on a babysit without titles", () => {
	const dir = mkdtempSync(path.join(tmpdir(), "pi-title-local-"));
	const wrapper = path.join(dir, "babysit");
	const realCli = Bun.which(process.env.PI_BABYSIT_CLI ?? "babysit");
	expect(realCli).not.toBeNull();
	writeFileSync(wrapper, `#!/usr/bin/env bun
import { appendFileSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
const args = process.argv.slice(2);
appendFileSync(process.env.TITLE_CALLS, JSON.stringify({ args }) + '\\n');
const result = spawnSync(process.env.REAL_BABYSIT, args, { stdio: 'inherit' });
process.exit(result.status ?? 1);
`, { mode: 0o755 });
	const script = path.join(dir, "scenario.ts");
	writeFileSync(script, `
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import extension from ${JSON.stringify(path.join(import.meta.dir, "index.ts"))};
const tools=new Map(); const hooks=new Map();
extension({registerTool:t=>tools.set(t.name,t),on:(n,h)=>hooks.set(n,h),registerCommand(){},registerMessageRenderer(){},sendMessage(){},getActiveTools:()=>[],getThinkingLevel:()=> 'low'});
const ctx={hasUI:false,cwd:process.cwd(),sessionManager:{getSessionId:()=> 'title-test',getSessionFile:()=> undefined},ui:{setStatus(){},theme:{fg:(_,s)=>s,bg:(_,s)=>s,bold:s=>s}}};
const calls=()=>readFileSync(process.env.TITLE_CALLS,'utf8').trim().split('\\n').filter(Boolean).map(s=>JSON.parse(s));
const titles=()=>calls().filter(c=>c.args[0]==='title');
const run=description=>tools.get('babysit_run').execute('call',{description,command:'printf ok',pty:false,foreground:true},undefined,undefined,ctx);
try {
  let r=await run('Local title check'); assert(!r.isError,JSON.stringify(r));
  for(let i=0;i<100&&titles().length===0;i++) await new Promise(res=>setTimeout(res,50));
  const [first]=titles(); assert(first,'no title call');
  const launch=calls().find(c=>c.args[0]==='run'); assert.deepEqual(first.args,['title','-s',launch.args[launch.args.indexOf('--id')+1],'--','Local title check']);
  r=await run('Second local title check'); assert(!r.isError,JSON.stringify(r)); await new Promise(res=>setTimeout(res,700));
  if(process.env.TITLES_SUPPORTED!=='1') assert.equal(titles().length,1,'a babysit without titles must not be asked again');
  else assert.equal(titles().length,2);
  console.log('local title scenarios passed');
} finally { await hooks.get('session_shutdown')({reason:'quit'}); }
`);
	try {
		const result = spawnSync(process.execPath, [script], { cwd: import.meta.dir, env: { ...process.env, PI_BABYSIT_CLI: wrapper, PI_BABYSIT_DIR: path.join(dir, "root"), REAL_BABYSIT: realCli!, TITLES_SUPPORTED: spawnSync(realCli!, ["title", "--help"]).status === 0 ? "1" : "0", TITLE_CALLS: path.join(dir, "calls.jsonl") }, encoding: "utf8", timeout: 30_000 });
		expect(result.status, result.stdout + result.stderr).toBe(0);
		expect(result.stdout).toContain("local title scenarios passed");
	} finally { rmSync(dir, { recursive: true, force: true }); }
}, 35_000);
