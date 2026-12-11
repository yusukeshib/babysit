import { expect, test } from "bun:test";
import { mkdtempSync, mkdirSync, readFileSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";

// Runs `source` in a fresh process with its own metadata root. `call(name,
// args, ctx?)` executes a babysit tool and returns `{ result, updates }`, where
// `updates` are the partial results the tool published while it ran.
function scenario(source: string, options: { fakeCli?: string; setup?: (root: string) => void } = {}) {
	const dir = mkdtempSync(path.join(tmpdir(), "pi-tool-result-links-"));
	const root = path.join(dir, "root");
	mkdirSync(path.join(root, "meta"), { recursive: true });
	options.setup?.(root);
	const env: Record<string, string> = { ...process.env as Record<string, string>, HOME: dir, PI_BABYSIT_DIR: root, PI_BABYSIT_RETENTION_DAYS: "0" };
	if (options.fakeCli) {
		const cli = path.join(dir, "babysit");
		writeFileSync(cli, options.fakeCli, { mode: 0o755 });
		env.PI_BABYSIT_CLI = cli;
	}
	const script = path.join(dir, "scenario.ts");
	writeFileSync(script, `
import assert from 'node:assert/strict';
import fs from 'node:fs';
import * as babysit from ${JSON.stringify(path.join(import.meta.dir, "index.ts"))};
const tools=new Map();
babysit.default({registerTool:t=>tools.set(t.name,t),on(){},registerMessageRenderer(){},registerCommand(){},getActiveTools:()=>[],getThinkingLevel:()=>'low',sendMessage(){}});
const uiCtx={hasUI:true,mode:'rpc',ui:{setStatus(){},notify(){},theme:{fg:(_,s)=>s,bg:(_,s)=>s,bold:s=>s}},cwd:${JSON.stringify(import.meta.dir)},sessionManager:{getSessionId:()=>'links',getSessionFile:()=>undefined},model:{provider:'fake',id:'fake'}};
const call=async(name,args,ctx=uiCtx)=>{const updates=[]; const result=await tools.get('babysit_'+name).execute('t',args,undefined,u=>updates.push(u),ctx); return {result,updates};};
const url=(host,session)=>'babysit://open?host='+encodeURIComponent(host)+'&session='+encodeURIComponent(session);
const noUrlInContent=(r)=>{const text=JSON.stringify(r.content); assert(!text.includes('babysit://')&&!text.includes('"links"'),text);};
const theme={fg:(_,s)=>s,bg:(_,s)=>s,bold:s=>s};
${source}
process.exit(0);
`);
	try {
		const result = spawnSync(process.execPath, [script], { cwd: import.meta.dir, env, encoding: "utf8", timeout: 60_000 });
		expect(result.status, result.stdout + result.stderr).toBe(0);
	} finally { rmSync(dir, { recursive: true, force: true }); }
}

const REMOTE = "ts://yusuke-t4";
const remoteIds = Array.from({ length: 25 }, (_, i) => `remote-${String(i).padStart(2, "0")}`);

test("check links remote sessions by host, caps list links at 20, and keeps content and details", () => {
	const version = JSON.parse(readFileSync(path.join(import.meta.dir, "package.json"), "utf8")).version;
	const snapshot = remoteIds.map((id) => ({ id: `${id}-abc123`, state: "running" }));
	scenario(`
const remote=${JSON.stringify(REMOTE)};
const ids=${JSON.stringify(remoteIds)};
// A single session: the initial partial and the result both link it on its host.
const one=await call('check',{description:'Inspect a remote job',id:'remote-03'});
assert(!one.result.isError,JSON.stringify(one.result));
const expected=[{text:'remote-03',url:url(remote,'remote-03-abc123')}];
assert.deepEqual(one.result.details.links,expected);
assert.equal(one.result.details.kind,'process');
assert.equal(typeof one.result.details.logPath,'string');
assert(one.updates.length>0,'no partial update');
for(const update of one.updates) {assert.deepEqual(update.details.links,expected); assert.deepEqual(update.content,[]);}
noUrlInContent(one.result);
assert.equal(one.result.content[0].text.includes('selected log'),true);
// List mode: the listed sessions in list order, capped at 20.
const list=await call('check',{description:'List sessions',state:'all'});
assert(!list.result.isError,JSON.stringify(list.result));
assert.equal(list.result.details.sessions.length,25);
assert.equal(list.result.details.total,25);
assert.equal(list.result.details.links.length,20);
assert.deepEqual(list.result.details.links,list.result.details.sessions.slice(0,20).map(s=>({text:s.id,url:url(remote,s.id+'-abc123')})));
assert.deepEqual(list.updates,[]);
noUrlInContent(list.result);
for(const id of ids) assert(list.result.content[0].text.includes(id));
// No session: unknown ids and empty lists carry no links.
const unknown=await call('check',{description:'Inspect an unknown job',id:'missing'});
assert(unknown.result.isError);
assert.equal(unknown.result.details.links,undefined);
assert.deepEqual(unknown.updates,[]);
// The exported helper links a session the same way.
assert.deepEqual(babysit.sessionToolLink('remote-03'),expected[0]);
assert.equal(babysit.sessionToolLink('missing'),undefined);
`, {
		fakeCli: `#!/usr/bin/env bun
const args=process.argv.slice(2);
if(args[0]==='--version') console.log('babysit ${version}');
else if(args.includes('events')) {const emit=v=>console.log(JSON.stringify(v)); emit({type:'hello',protocol:1}); emit({type:'snapshot',sessions:args.includes('--host')?${JSON.stringify(snapshot)}:[]}); const rl=(await import('node:readline')).createInterface({input:process.stdin}); rl.on('line',line=>emit({type:'synced',sync:JSON.parse(line).sync})); await new Promise(r=>rl.on('close',r));}
else if(args.includes('log')) console.log('selected log');
else process.exit(1);
`,
		setup: (root) => {
			remoteIds.forEach((id, i) => writeFileSync(path.join(root, "meta", `${id}.json`), JSON.stringify({
				kind: "process", description: `Remote job ${i}`, command: "sleep 600", host: REMOTE, namespace: "pi/links", babysitId: `${id}-abc123`, startedAt: Date.now() - i * 1000,
			})));
		},
	});
});

test("run, check, send, wait, and kill link their local sessions without changing content", () => {
	scenario(`
const local=id=>[{text:id,url:url('local',JSON.parse(fs.readFileSync(process.env.PI_BABYSIT_DIR+'/meta/'+id+'.json','utf8')).babysitId)}];
const started=[];
try {
 // Failures before a session exists carry no links and publish nothing.
 for(const args of [{description:'Bad run'},{description:'Bad agent',profile:'subagent'},{description:'Both',command:'true',profile:'subagent',task:'x'}]) {
  const bad=await call('run',args);
  assert(bad.result.isError,JSON.stringify(bad.result));
  assert.equal(bad.result.details.links,undefined);
  assert.deepEqual(bad.updates,[]);
 }
 // A background start links the session from its started result and its announcement.
 const run=await call('run',{description:'Echo input',name:'links-echo',command:'IFS= read -r line; printf "GOT:%s\\\\n" "$line"; sleep 60',continueAfterStart:true});
 assert(!run.result.isError,JSON.stringify(run.result));
 const id=run.result.details.id; started.push(id);
 const links=local(id);
 assert(links[0].url.startsWith('babysit://open?host=local&session='+encodeURIComponent(id)+'-'),links[0].url);
 assert.deepEqual(run.result.details.links,links);
 assert.equal(run.result.details.status,'started');
 assert.equal(run.result.details.kind,'process');
 assert.equal(run.result.content[0].text.startsWith('Process started (id: '+id+').'),true);
 noUrlInContent(run.result);
 assert.deepEqual(run.updates,[{content:[],details:{id,kind:'process',links}}]);
 // The TUI renders the announcement as nothing and the started result as before.
 const runTool=tools.get('babysit_run');
 assert.deepEqual(runTool.renderResult(run.updates[0],{expanded:false,isPartial:true},theme,{isError:false}).render(200),[]);
 for(const [name,args] of [
  ['check',{description:'Inspect echo',id}],
  ['send',{description:'Send a line',id,text:'hello'}],
  ['wait',{description:'Await echo',id,expect:'GOT:hello',timeout:'10s'}],
  ['check',{description:'Read echo',id,pattern:'GOT'}],
 ]) {
  const r=await call(name,args);
  assert(!r.result.isError,name+': '+JSON.stringify(r.result));
  assert.deepEqual(r.result.details.links,links,name);
  assert(r.updates.length>0,name+': no partial update');
  for(const update of r.updates) assert.deepEqual(update.details.links,links,name);
  noUrlInContent(r.result);
 }
 // Multi-session waits link every named session in argument order.
 const second=await call('run',{description:'Quick second',command:'sleep 1',continueAfterStart:true});
 const third=await call('run',{description:'Quick third',command:'sleep 1',continueAfterStart:true});
 started.push(second.result.details.id,third.result.details.id);
 const waited=await call('wait',{description:'Await both',ids:[third.result.details.id,second.result.details.id],timeout:'20s'});
 assert(!waited.result.isError,JSON.stringify(waited.result));
 assert.deepEqual(waited.result.details.links,[...local(third.result.details.id),...local(second.result.details.id)]);
 assert.equal(waited.result.details.completions.length,2);
 noUrlInContent(waited.result);
 // An unknown id is not linked, a known one is.
 const mixed=await call('wait',{description:'Duplicate ids',ids:[id,'missing',id]});
 assert(mixed.result.isError);
 assert.deepEqual(mixed.result.details.links,links);
 const killed=await call('kill',{description:'Stop echo',id});
 assert(!killed.result.isError,JSON.stringify(killed.result));
 assert.deepEqual(killed.result.details.links,links);
 assert.equal(killed.result.details.id,id);
 noUrlInContent(killed.result);
 // A foreground run links the session it waited for, announced before it ends.
 const fg=await call('run',{description:'Foreground echo',command:'echo fg-done',foreground:true});
 assert(!fg.result.isError,JSON.stringify(fg.result));
 started.push(fg.result.details.id);
 const fgLinks=local(fg.result.details.id);
 assert.deepEqual(fg.result.details.links,fgLinks);
 assert.equal(fg.result.details.status,'success');
 assert(fg.result.content[0].text.includes('fg-done'));
 noUrlInContent(fg.result);
 assert.deepEqual(fg.updates,[{content:[],details:{id:fg.result.details.id,kind:'process',links:fgLinks}}]);
} finally {
 for(const id of started) await call('kill',{description:'Clean up',id}).catch(()=>{});
}
`);
}, 70_000);
