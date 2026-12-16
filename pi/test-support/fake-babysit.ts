// Test double for the babysit CLI, plus a runner for scenarios that load the
// extension in a fresh process (its module-level state must not leak between
// tests). Not shipped: package.json lists the published files explicitly.
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";

/**
 * A fake `babysit` with a JSON state file (FAKE_STATE):
 * - `sessions[host][babysitId]`: registry records, streamed by `events`.
 * - `calls`: every invocation's argv (after `--host H` was removed), host, and
 *   the BABYSIT_SESSION_ID / BABYSIT_NAMESPACE it inherited (`env`), except
 *   `activity` calls, which the extension makes on its own at any time.
 * - `activity`: every `activity` call's `{ host, args }`; `activityError`
 *   (`{ code, stderr }`) makes them fail.
 *   `agentEnv` names the agent launch variables it inherited (PI_BABYSIT_SUBAGENT, limits).
 * - `run -d` records `parent` (the inherited BABYSIT_SESSION_ID, as babysit
 *   does, or none with `--no-parent`) and `cmd` (the wrapped command) in the new record.
 * - `status -s ID --json` reports the record with `output_bytes` (log size).
 * - `list --all-hosts --json` prints every host's records with a `host` field;
 *   `listErrors` (host labels) are reported on stderr with exit 1, like babysit.
 * - `logs[babysitId]`: log text (default "output of <id>"). `--since` reads
 *   honor `--until` and `--skip-json` (top-level K=V rules, complete lines
 *   become babysit's length markers); `--timestamps` returns
 *   `timestamps[babysitId]` rows `[start, length, ms]` overlapping the range.
 *   `oldTimestamps: true` rejects `--until` with `--timestamps` (exit 2), as
 *   babysit did before it allowed the combination.
 * - `run`: `{ code, stderr, record? }` makes `run -d` fail; `record` is
 *   registered first (babysit keeps a record of a command that could not
 *   start).
 * - `waitExit[babysitId]`: exit code a `wait` records before returning.
 *   `waitHang: true`: a `wait` on a running session without one blocks until
 *   it is terminated, like babysit's `wait --timeout 0`.
 * - `logDelayMs`: delay before every `log` answer.
 * - `followOpen: true`: `log --follow` stays open after writing the log, like
 *   babysit's follower of a running session, until it is terminated; each
 *   SIGTERM it gets counts in `followStops`.
 * - `disposition`: `data.disposition` of `prompt` and `steer` responses.
 * - `splitLogAt`: plain `log` output is written in two chunks split at this byte.
 * - `expect`: `{ code, stderr }` result of `expect` (default exit 124), after
 *   `expectDelayMs`. A match with `--json` prints `{matched, offset}`, where
 *   `offset` is the log end (`expectOffset` overrides it), as babysit reports
 *   how far it had read.
 * - `hostDown[host]`: every call for that host fails like a lost tailnet
 *   connection (exit 255): `true` always, a number for that many more calls.
 * - `hangEvents`: hosts whose `events` never answers (silently dropped SSH).
 * - `dropEvents`: hosts whose open `events` streams end (a lost connection).
 * - `hosts`: the rows `hosts --json` prints (default []).
 * - `sessionStats`: the data of `get_session_stats` responses to RPC sends.
 * - `rpcTrailer`: text appended after every RPC response (output an agent
 *   writes right after answering, such as streaming updates).
 * - `versions[host]`: the babysit version `events` announces in its hello
 *   (default 0.43.0; null sends none, like versions before it).
 * - `hostsError`: `{ code, stderr }` result of `hosts`.
 * - `killDelayMs`, `killResult`: delay of `kill`, and the record it leaves
 *   (default `{ state: 'killed', alive: false }`). `killError`
 *   (`{ code, stderr }`) makes `kill` fail and leave the record as it is.
 * Every call ends once its parent process is gone (FAKE_NO_PARENT_GUARD=1
 * turns that off, to test the extension's own cleanup).
 * Positional values that start with `-` and are not after `--` are rejected
 * as clap does (`-h` prints help and exits 0), so tests notice a missing `--`.
 */
export const FAKE_BABYSIT = `#!/usr/bin/env bun
import fs from 'node:fs';
const file = process.env.FAKE_STATE;
const lock = file + '.lock';
const sleeper = new Int32Array(new SharedArrayBuffer(4));
// Only a held lock is waited for: once the test removed its state directory,
// mkdir fails with ENOENT forever and the call must end, not spin.
const acquire = () => { for (;;) { try { fs.mkdirSync(lock); return; } catch (error) { if (error?.code !== 'EEXIST') process.exit(1); Atomics.wait(sleeper, 0, 0, 5); } } };
// The extension starts this in its own process group, so nothing signals it
// when the test process ends: end with the parent (log --follow, events and
// hangs would otherwise run forever).
const parent = process.ppid;
if (!process.env.FAKE_NO_PARENT_GUARD) setInterval(() => { if (process.ppid !== parent) process.exit(0); }, 500).unref();
const release = () => fs.rmdirSync(lock);
const update = (fn) => { acquire(); try { const s = JSON.parse(fs.readFileSync(file, 'utf8')); const r = fn(s); fs.writeFileSync(file + '.tmp', JSON.stringify(s)); fs.renameSync(file + '.tmp', file); return r; } finally { release(); } };
const read = () => JSON.parse(fs.readFileSync(file, 'utf8'));
let args = process.argv.slice(2);
let host = 'local';
if (args[0] === '--host') { host = args[1]; args = args.slice(2); }
if (args[0] === 'activity') {
	const error = update((s) => { (s.activity ??= []).push({ host, args }); return s.activityError; });
	if (error) { console.error(error.stderr); process.exit(error.code); }
	process.exit(0);
}
const agentEnv = ['PI_BABYSIT_SUBAGENT', 'PI_BABYSIT_REAP_AFTER', 'PI_BABYSIT_TIMEOUT', 'PI_BABYSIT_MAX_COST', 'PI_BABYSIT_MAX_TURNS', 'PI_BABYSIT_MAX_TOOL_CALLS', 'PI_BABYSIT_MAX_USAGE_TOKENS'].filter((name) => process.env[name] !== undefined);
update((s) => { s.calls.push({ host, args, env: { BABYSIT_SESSION_ID: process.env.BABYSIT_SESSION_ID ?? null, BABYSIT_NAMESPACE: process.env.BABYSIT_NAMESPACE ?? null }, agentEnv }); });
if (update((s) => { const down = s.hostDown?.[host]; if (typeof down === 'number' && down > 0) s.hostDown[host] = down - 1; return down === true || (typeof down === 'number' && down > 0); })) {
	console.error('babysit: ' + host + ': connection reset by peer'); process.exit(255);
}
const command = args[0];
const sep = args.indexOf('--');
const before = sep < 0 ? args : args.slice(0, sep);
const id = before.includes('-s') ? before[before.indexOf('-s') + 1] : undefined;
const positionals = sep < 0 ? [] : args.slice(sep + 1);
const flagValue = (name) => { const i = before.indexOf(name); if (i >= 0) return before[i + 1]; const eq = before.find((a) => a.startsWith(name + '=')); return eq?.slice(name.length + 1); };
// clap reads a hyphen-leading value before '--' as an option.
if (['send', 'expect', 'key'].includes(command)) {
	const valued = new Set(['-s', '--since', '--timeout']);
	const bare = new Set(['--json', '--no-newline', '-n', '--raw', '--from-now', '--screen']);
	for (let i = 1; i < before.length; i++) {
		const arg = before[i];
		if (valued.has(arg)) { i++; continue; }
		if (bare.has(arg) || !arg.startsWith('-')) continue;
		if (arg === '-h' || arg === '--help') { console.log('Usage: babysit ' + command + ' [OPTIONS]'); process.exit(0); }
		console.error("error: unexpected argument '" + arg + "' found"); process.exit(2);
	}
}
if (command === 'log') {
	if (read().oldTimestamps && before.includes('--until') && before.includes('--timestamps')) { console.error("error: the argument '--until <BYTES>' cannot be used with '--timestamps'"); process.exit(2); }
	const i = before.indexOf('--grep');
	if (i >= 0 && before[i + 1]?.startsWith('-')) { console.error("error: a value is required for '--grep <GREP>'"); process.exit(2); }
}
const sessions = () => read().sessions[host] ?? {};
const exit = (code, stderr) => { if (stderr) console.error(stderr); process.exit(code); };
if (command === '--version') { console.log('babysit 0.29.0'); process.exit(0); }
if (command === 'events' && (read().hangEvents ?? []).includes(host)) {
	// A host that silently drops packets: no reply until the reader gives up.
	await new Promise(() => {});
}
if (command === 'events') {
	const emit = (value) => console.log(JSON.stringify(value));
	const version = read().versions?.[host];
	emit({ type: 'hello', protocol: 1, ...(version === null ? {} : { version: version ?? '0.43.0' }) });
	emit({ type: 'snapshot', sessions: Object.values(sessions()) });
	// Push changes like babysit does, and answer sync barriers.
	let last = JSON.stringify(sessions());
	setInterval(() => {
		if ((read().dropEvents ?? []).includes(host)) process.exit(255);
		const now = sessions();
		const text = JSON.stringify(now);
		if (text === last) return;
		last = text;
		for (const session of Object.values(now)) emit({ type: 'changed', session });
	}, 100);
	const rl = (await import('node:readline')).createInterface({ input: process.stdin });
	rl.on('line', (line) => { for (const session of Object.values(sessions())) emit({ type: 'changed', session }); emit({ type: 'synced', sync: JSON.parse(line).sync }); });
	await new Promise((resolve) => rl.on('close', resolve));
	process.exit(0);
}
if (command === 'run') {
	const rid = flagValue('--id');
	const failure = read().run;
	update((s) => {
		const record = failure ? failure.record : { state: 'running', alive: true, parent: before.includes('--no-parent') ? null : process.env.BABYSIT_SESSION_ID ?? null, cmd: positionals };
		if (record) (s.sessions[host] ??= {})[rid] = { id: rid, ...record };
	});
	if (failure) exit(failure.code, failure.stderr);
	console.log(JSON.stringify({ id: rid }));
	process.exit(0);
}
if (command === 'hosts') {
const state = read();
if (state.hostsError) exit(state.hostsError.code, state.hostsError.stderr);
console.log(JSON.stringify(state.hosts ?? []));
process.exit(0);
}
if (command === 'list' && args.includes('--all-hosts')) {
	const state = read();
	const rows = [];
	for (const [label, records] of Object.entries(state.sessions)) {
		if ((state.listErrors ?? []).includes(label)) continue;
		for (const record of Object.values(records)) rows.push({ ...record, host: label });
	}
	console.log(JSON.stringify(rows));
	for (const label of state.listErrors ?? []) console.error('babysit: ' + label + ': unreachable');
	process.exit((state.listErrors ?? []).length ? 1 : 0);
}
const session = id === undefined ? undefined : sessions()[id];
if (command === 'title') process.exit(0);
if (!session) exit(1, 'error: no such session: ' + id);
if (command === 'wait') {
	const code = read().waitExit?.[id];
	if (session.state === 'running' && code === undefined && read().waitHang) await new Promise(() => {});
	if (session.state === 'running' && code === undefined) exit(124);
	if (session.state === 'running') update((s) => Object.assign(s.sessions[host][id], { state: 'exited', alive: false, exit_code: code }));
	process.exit(0);
}
if (command === 'kill') {
	const delay = read().killDelayMs ?? 0;
	if (delay) await new Promise((resolve) => setTimeout(resolve, delay));
	const killError = read().killError;
	if (killError) exit(killError.code, killError.stderr);
	update((s) => Object.assign(s.sessions[host][id], s.killResult ?? { state: 'killed', alive: false }));
	console.log(JSON.stringify({ killed: true, confirmed: true }));
	process.exit(0);
}
if (command === 'log') {
	const delay = read().logDelayMs ?? 0;
	if (delay) await new Promise((resolve) => setTimeout(resolve, delay));
	let text = read().logs?.[id] ?? 'output of ' + id + '\\n';
	const grep = flagValue('--grep');
	if (grep !== undefined) {
		let re;
		try { re = new RegExp(grep); } catch { exit(1, 'error: invalid --grep regex'); }
		text = text.split('\\n').filter((line) => re.test(line)).join('\\n');
	}
	const bytes = Buffer.from(text);
	const since = Math.max(0, Number(flagValue('--since') ?? 0) || 0);
	if (before.includes('--json')) {
		let end = bytes.length;
		const until = flagValue('--until');
		if (until !== undefined) { const lf = bytes.indexOf(10, Math.max(0, Number(until) - 1)); end = Number(until) <= since ? since : lf < 0 ? bytes.length : lf + 1; }
		let out = bytes.subarray(since, end).toString();
		const rules = before.flatMap((arg, i) => arg === '--skip-json' ? [Object.fromEntries(before[i + 1].split(',').map((kv) => kv.split('=')))] : []);
		if (rules.length) {
			const parts = out.split('\\n');
			const tail = parts.pop();
			out = parts.map((line) => { let event; try { event = JSON.parse(line); } catch { return line; } return rules.some((rule) => Object.entries(rule).every(([k, v]) => event[k] === v)) ? '\\x1b_babysit-skip:' + (Buffer.byteLength(line) + 1) + '\\x1b\\\\' : line; }).map((line) => line + '\\n').join('') + tail;
		}
		const timestamps = before.includes('--timestamps') ? (read().timestamps?.[id] ?? []).filter(([start, length]) => start + length > since && start < end) : undefined;
		console.log(JSON.stringify({ text: out, offset: end, done: session.state !== 'running', ...(timestamps ? { timestamps } : {}) }));
		process.exit(0);
	}
	if (before.includes('--follow') && read().followOpen) {
		process.on('SIGTERM', () => { update((s) => { s.followStops = (s.followStops ?? 0) + 1; }); process.exit(0); });
		process.stdout.write(bytes.subarray(since));
		await new Promise(() => {});
	}
	if (before.includes('--follow')) { process.stdout.write(bytes.subarray(since), () => process.exit(0)); await new Promise(() => {}); }
	const split = read().splitLogAt;
	if (split === undefined) { process.stdout.write(bytes); process.exit(0); }
	// Two pipe writes, so the reader gets two chunks split at byte 'split'.
	process.stdout.write(bytes.subarray(0, split));
	await new Promise((resolve) => setTimeout(resolve, 100));
	process.stdout.write(bytes.subarray(split), () => process.exit(0));
	await new Promise(() => {});
}
if (command === 'expect') {
	const delay = read().expectDelayMs ?? 0;
	if (delay) await new Promise((resolve) => setTimeout(resolve, delay));
	const configured = read().expect;
	if (configured) exit(configured.code, configured.stderr);
	// Search the log from --since like babysit (JavaScript syntax suffices for
	// the patterns pi-babysit uses).
	const pattern = positionals.at(-1) ?? before.at(-1);
	const flags = pattern.startsWith('(?m)') ? 'm' : '';
	const all = Buffer.from(read().logs?.[id] ?? '');
	const log = all.subarray(Math.max(0, Number(flagValue('--since') ?? 0) || 0)).toString();
	const match = new RegExp(flags ? pattern.slice(4) : pattern, flags).exec(log);
	if (!match) exit(124);
	console.log(before.includes('--json') ? JSON.stringify({ matched: match[0], offset: read().expectOffset ?? all.length }) : match[0]);
	process.exit(0);
}
if (command === 'send' || command === 'key') {
	// An RPC command (a JSON object with a type) gets pi's response appended
	// to the log; the reply carries the log offset before it, like babysit.
	const payload = positionals.at(-1) ?? before.at(-1);
	let rpc;
	try { rpc = JSON.parse(payload); } catch {}
	const offset = update((s) => {
		const current = s.logs?.[id] ?? '';
		if (rpc && typeof rpc.type === 'string') {
			const response = { ...(rpc.id ? { id: rpc.id } : {}), type: 'response', command: rpc.type, success: true, ...(rpc.type === 'get_state' ? { data: { isStreaming: s.streaming ?? false, model: { id: 'fake-model' } } } : {}), ...(rpc.type === 'get_session_stats' && s.sessionStats ? { data: s.sessionStats } : {}), ...((rpc.type === 'prompt' || rpc.type === 'steer') && s.disposition ? { data: { disposition: s.disposition } } : {}) };
			(s.logs ??= {})[id] = current + JSON.stringify(response) + '\\n' + (s.rpcTrailer ?? '');
		}
		return Buffer.byteLength(current);
	});
	console.log(JSON.stringify({ sent: true, offset }));
	process.exit(0);
}
if (command === 'screenshot') { console.log('screen'); process.exit(0); }
if (command === 'status') { console.log(JSON.stringify({ status: { ...session, output_bytes: Buffer.byteLength(read().logs?.[id] ?? '') } })); process.exit(0); }
exit(1, 'unexpected ' + args.join(' '));
`;

/**
 * Run `body` (top-level await allowed) in a fresh bun process with the
 * extension loaded and the fake babysit on PI_BABYSIT_CLI. The body sees:
 * `tools`, `hooks`, `messages`, `ctx`, `call(name, args, signal?)`,
 * `read()`/`set(values)` for the fake's state, `meta(id)`, `writeMeta(id, value)`,
 * `startSession()` (runs session_start: namespace `pi/fake`, poller on), and
 * `assert`. Returns the process result.
 */
/** The babysit session a scenario's extension runs as (BABYSIT_SESSION_ID). */
export const FAKE_PI_SESSION = "pi-test";

export function runFakeScenario(
	body: string,
	initialState: Record<string, unknown> = {},
	options: { env?: Record<string, string | undefined>; timeoutMs?: number } = {},
): { status: number | null; stdout: string; stderr: string } {
	const dir = mkdtempSync(path.join(tmpdir(), "pi-babysit-fake-"));
	try {
		const fake = path.join(dir, "babysit");
		writeFileSync(fake, FAKE_BABYSIT, { mode: 0o755 });
		const state = path.join(dir, "state.json");
		writeFileSync(state, JSON.stringify({ sessions: {}, calls: [], ...initialState }));
		const script = path.join(dir, "scenario.ts");
		writeFileSync(script, `
import assert from 'node:assert/strict';
import fs from 'node:fs';
import extension from ${JSON.stringify(path.join(import.meta.dir, "..", "index.ts"))};
const tools = new Map(); const hooks = new Map(); const messages = []; const usages = [];
extension({ registerTool: (t) => tools.set(t.name, t), on: (n, h) => hooks.set(n, h), getActiveTools: () => [], getThinkingLevel: () => 'low', sendMessage: (m) => messages.push(m), appendUsage: (u) => usages.push(u) });
const ctx = { hasUI: true, mode: 'rpc', cwd: ${JSON.stringify(dir)}, isIdle: () => true, ui: { setStatus() {}, setWidget() {}, notify() {}, theme: { fg: (_, s) => s, bg: (_, s) => s, bold: (s) => s } }, sessionManager: { getSessionId: () => 'fake', getSessionFile: () => undefined, getLeafEntry: () => undefined }, model: { provider: 'test', id: 'test' } };
const call = async (name, args, signal) => { args = { description: 'Exercise babysit_' + name, ...args }; try { return await tools.get('babysit_' + name).execute('call', args, signal, undefined, ctx); } catch (e) { return { isError: true, content: [{ type: 'text', text: e.message }], details: {}, thrown: true }; } };
const read = () => JSON.parse(fs.readFileSync(process.env.FAKE_STATE, 'utf8'));
const set = (values) => fs.writeFileSync(process.env.FAKE_STATE, JSON.stringify({ ...read(), ...values }));
// Metadata lives in PI_BABYSIT_DIR until session_start moves it to <dir>/fake.
let metaRoot = process.env.PI_BABYSIT_DIR;
const startSession = async () => { await hooks.get('session_start')({}, ctx); metaRoot = process.env.PI_BABYSIT_DIR + '/fake'; };
const metaFile = (id) => metaRoot + '/meta/' + id + '.json';
const meta = (id) => fs.existsSync(metaFile(id)) ? JSON.parse(fs.readFileSync(metaFile(id), 'utf8')) : null;
const writeMeta = (id, value) => { fs.mkdirSync(metaRoot + '/meta', { recursive: true }); fs.writeFileSync(metaFile(id), JSON.stringify(value)); };
const text = (result) => result.content.map((part) => part.text ?? '').join('');
${body}
console.log('scenario passed');
process.exit(0);
`);
		const env: Record<string, string | undefined> = {
			...process.env,
			PI_BABYSIT_CLI: fake,
			PI_BABYSIT_DIR: path.join(dir, "root"),
			PI_BABYSIT_RETENTION_DAYS: "0",
			PI_BABYSIT_QUICK_GRACE: "200ms",
			FAKE_STATE: state,
		};
		// The parent pi's own scope must not leak into the extension under test
		// (a scenario may still set it through `options.env`).
		for (const name of [
			"BABYSIT_NAMESPACE",
			"BABYSIT_SESSION_ID",
			"PI_BABYSIT_SUBAGENT",
			"PI_BABYSIT_REAP_AFTER",
			"PI_BABYSIT_TIMEOUT",
			"PI_BABYSIT_MAX_COST",
			"PI_BABYSIT_MAX_TURNS",
			"PI_BABYSIT_MAX_TOOL_CALLS",
			"PI_BABYSIT_MAX_USAGE_TOKENS",
		]) delete env[name];
		// The extension runs as a babysit session, as every agent and every pi in
		// babysit-app does: what it starts records this parent (startedHere). A
		// scenario of a pi outside babysit passes BABYSIT_SESSION_ID: undefined.
		env.BABYSIT_SESSION_ID = FAKE_PI_SESSION;
		Object.assign(env, options.env);
		for (const [name, value] of Object.entries(env)) if (value === undefined) delete env[name];
		const result = spawnSync(process.execPath, [script], {
			cwd: path.join(import.meta.dir, ".."),
			env: env as NodeJS.ProcessEnv,
			encoding: "utf8",
			timeout: options.timeoutMs ?? 30_000,
		});
		return { status: result.status, stdout: result.stdout, stderr: result.stderr };
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}

/**
 * Kill every live session of the real babysit (PI_BABYSIT_CLI) whose command
 * is `program` (a test's unique fake binary), so a scenario stopped before its
 * own cleanup leaves nothing running. Matching the unique program path never
 * reaches another session.
 */
export function killSessionsRunning(program: string): void {
	const binary = process.env.PI_BABYSIT_CLI ?? "babysit";
	const env: NodeJS.ProcessEnv = { ...process.env };
	delete env.BABYSIT_DIR;
	delete env.BABYSIT_NAMESPACE;
	const listed = spawnSync(binary, ["list", "--json"], { env, encoding: "utf8", timeout: 10_000 });
	let rows: Array<{ id?: unknown; cmd?: unknown; alive?: unknown }> = [];
	try {
		rows = JSON.parse(listed.stdout);
	} catch {
		return;
	}
	for (const row of rows) {
		if (row.alive && typeof row.id === "string" && Array.isArray(row.cmd) && row.cmd[0] === program) {
			spawnSync(binary, ["kill", "-s", row.id, "--json"], { env, encoding: "utf8", timeout: 5_000 });
		}
	}
}
