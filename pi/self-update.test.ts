import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";

// Starts a session against a fake babysit that reports `version`, with a
// temporary HOME whose ~/.babysit/pi is this extension when `installed`.
// Returns the recorded `babysit pi …` calls and the notifications shown.
function runSelfUpdate(version: string, installed: boolean): { calls: string[]; notes: string[] } {
	const dir = mkdtempSync(path.join(tmpdir(), "pi-self-update-"));
	const home = path.join(dir, "home");
	mkdirSync(path.join(home, ".babysit"), { recursive: true });
	if (installed) symlinkSync(import.meta.dir, path.join(home, ".babysit", "pi"));
	const calls = path.join(dir, "calls.log");
	const fake = path.join(dir, "babysit");
	writeFileSync(
		fake,
		`#!/usr/bin/env bun
import fs from 'node:fs';
const args = process.argv.slice(2);
fs.appendFileSync(${JSON.stringify(calls)}, args.join(' ') + '\\n');
if (args[0] === '--version') console.log('babysit ${version}');
else if (args[0] === 'pi') {}
else if (args[0] === 'events') {
	const emit = value => console.log(JSON.stringify(value));
	emit({ type: 'hello', protocol: 1 });
	emit({ type: 'snapshot', sessions: [] });
	const rl = (await import('node:readline')).createInterface({ input: process.stdin });
	rl.on('line', line => emit({ type: 'synced', sync: JSON.parse(line).sync }));
	await new Promise(resolve => rl.on('close', resolve));
}
else { console.error('error: session not found'); process.exit(1); }
`,
		{ mode: 0o755 },
	);
	const script = path.join(dir, "scenario.ts");
	writeFileSync(
		script,
		`
import extension from ${JSON.stringify(path.join(import.meta.dir, "index.ts"))};
const hooks = new Map(); const notes = [];
extension({registerTool(){},on:(n,h)=>hooks.set(n,h),registerCommand(){},registerMessageRenderer(){},getActiveTools:()=>[],setActiveTools(){},getThinkingLevel:()=>'low',sendMessage(){}});
const ctx={hasUI:true,mode:'tui',ui:{notify:m=>notes.push(m),setWidget(){},theme:{fg:(_,s)=>s,bg:(_,s)=>s,bold:s=>s}},cwd:'/tmp',isIdle:()=>true,sessionManager:{getSessionId:()=>'fake',getSessionFile:()=>'/tmp/s.jsonl'},model:{provider:'t',id:'t'}};
await hooks.get('session_start')({}, ctx);
await new Promise(r => setTimeout(r, 1500));
await hooks.get('session_start')({}, ctx);
await new Promise(r => setTimeout(r, 500));
await hooks.get('session_shutdown')({ reason: 'quit' });
console.log('NOTES' + JSON.stringify(notes));
`,
	);
	try {
		const result = spawnSync(process.execPath, [script], {
			cwd: import.meta.dir,
			env: { ...process.env, HOME: home, PI_BABYSIT_CLI: fake, PI_BABYSIT_DIR: path.join(dir, "root"), PI_BABYSIT_RETENTION_DAYS: "0" },
			encoding: "utf8",
			timeout: 30_000,
		});
		expect(result.status, result.stdout + result.stderr).toBe(0);
		const notes = JSON.parse(/NOTES(.*)/.exec(result.stdout)?.[1] ?? "[]");
		const lines = readFileSync(calls, "utf8").trim().split("\n");
		return { calls: lines.filter((l) => l.startsWith("pi ")), notes };
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}

const ownVersion = JSON.parse(readFileSync(path.join(import.meta.dir, "package.json"), "utf8")).version;

test("a newer babysit rewrites the installed extension once and asks for /reload", () => {
	const { calls, notes } = runSelfUpdate("99.0.0", true);
	expect(calls).toEqual(["pi install --files-only"]);
	expect(notes).toContain("pi-babysit updated to 99.0.0; run /reload");
}, 40_000);

test("an extension loaded from elsewhere is not updated", () => {
	const { calls, notes } = runSelfUpdate("99.0.0", false);
	expect(calls).toEqual([]);
	expect(notes.some((n: string) => n.includes("updated"))).toBe(false);
}, 40_000);

test("a matching babysit version does nothing", () => {
	const { calls } = runSelfUpdate(ownVersion, true);
	expect(calls).toEqual([]);
}, 40_000);
