/**
 * The `babysit` CLI: every session operation goes through it, on this
 * machine or on a tailnet host (`--host ts://<name>`).
 */
import { spawn } from "node:child_process";

export const BABYSIT_BIN = process.env.BABYSIT_CLAUDE_BABYSIT_BIN || "babysit";
export const LOCAL_HOST = "local";

/**
 * The environment a Claude agent is launched with (`babysit run --env`): the
 * marker that makes its hooks enforce its limits, and the limits. Each belongs
 * to that agent alone; babysit invocations drop them so nothing it starts
 * inherits them.
 */
export const AGENT_ENV = {
	subagent: "BABYSIT_SUBAGENT",
	reapAfter: "BABYSIT_AGENT_REAP_AFTER",
	timeout: "BABYSIT_AGENT_TIMEOUT",
	maxCost: "BABYSIT_AGENT_MAX_COST",
	maxTurns: "BABYSIT_AGENT_MAX_TURNS",
	maxToolCalls: "BABYSIT_AGENT_MAX_TOOL_CALLS",
	maxUsageTokens: "BABYSIT_AGENT_MAX_USAGE_TOKENS",
} as const;

export interface BsResult {
	stdout: string;
	stderr: string;
	code: number;
}

export interface BsOptions {
	host?: string;
	signal?: AbortSignal;
	cwd?: string;
	/** Bound for stdout; the newest bytes are kept. */
	maxStdoutBytes?: number;
	/** Kill the CLI after this long (code 124). */
	timeoutMs?: number;
}

/** The environment for every babysit invocation. */
export function babysitEnv(base: NodeJS.ProcessEnv = process.env): NodeJS.ProcessEnv {
	const env = { ...base };
	// An inherited state root or namespace (for example babysit-app's) must not
	// move the sessions started here.
	delete env.BABYSIT_DIR;
	delete env.BABYSIT_NAMESPACE;
	for (const name of Object.values(AGENT_ENV)) delete env[name];
	return env;
}

export function bs(args: string[], opts: BsOptions = {}): Promise<BsResult> {
	const full = opts.host && opts.host !== LOCAL_HOST ? ["--host", opts.host, ...args] : args;
	return new Promise((resolve) => {
		if (opts.signal?.aborted) return resolve({ stdout: "", stderr: "aborted", code: 130 });
		const child = spawn(BABYSIT_BIN, full, { cwd: opts.cwd, env: babysitEnv(), stdio: ["ignore", "pipe", "pipe"], detached: true });
		let stdout = "";
		let stderr = "";
		let settled = false;
		const kill = () => {
			try {
				if (child.pid) process.kill(-child.pid, "SIGTERM");
			} catch {
				child.kill("SIGTERM");
			}
		};
		const timer = opts.timeoutMs ? setTimeout(kill, opts.timeoutMs) : undefined;
		const onAbort = () => kill();
		opts.signal?.addEventListener("abort", onAbort, { once: true });
		const settle = (result: BsResult) => {
			if (settled) return;
			settled = true;
			if (timer) clearTimeout(timer);
			opts.signal?.removeEventListener("abort", onAbort);
			resolve(result);
		};
		child.stdout.setEncoding("utf8");
		child.stderr.setEncoding("utf8");
		child.stdout.on("data", (d: string) => {
			stdout += d;
			if (opts.maxStdoutBytes && stdout.length > opts.maxStdoutBytes * 2) stdout = stdout.slice(-opts.maxStdoutBytes);
		});
		child.stderr.on("data", (d: string) => {
			stderr += d;
		});
		child.on("error", (error) => {
			const hint = (error as NodeJS.ErrnoException).code === "ENOENT"
				? `The \`babysit\` binary was not found (tried "${BABYSIT_BIN}"). Install babysit: https://github.com/yusukeshib/babysit`
				: String(error);
			settle({ stdout, stderr: hint, code: 127 });
		});
		child.on("close", (code, signal) => {
			if (opts.maxStdoutBytes && stdout.length > opts.maxStdoutBytes) stdout = stdout.slice(-opts.maxStdoutBytes);
			settle({ stdout, stderr: stderr || (opts.signal?.aborted ? "aborted" : ""), code: code ?? (signal === "SIGTERM" && timer ? 124 : 1) });
		});
	});
}

/** Fire-and-forget babysit call that outlives this process (hooks). */
export function bsDetached(args: string[], host?: string): void {
	const full = host && host !== LOCAL_HOST ? ["--host", host, ...args] : args;
	try {
		const child = spawn(BABYSIT_BIN, full, { env: babysitEnv(), stdio: "ignore", detached: true });
		child.on("error", () => undefined);
		child.unref();
	} catch {
		/* best effort */
	}
}

/** A session row of `babysit list --json` / `status`. */
export interface BsSession {
	id: string;
	host?: string;
	state: string;
	status?: string;
	alive?: boolean;
	exit_code?: number | null;
	cmd?: string[];
	cwd?: string;
	parent?: string | null;
	title?: string | null;
	note?: string | null;
	activity?: string | null;
	started_at?: string;
	last_change?: string;
	output_bytes?: number;
}

/** `state` with a dead worker shown as dead (babysit's `status`). */
export function effectiveState(session: BsSession): string {
	return session.status === "dead" ? "dead" : session.state;
}

export async function listSessions(host: string, signal?: AbortSignal): Promise<{ sessions: BsSession[]; error?: string }> {
	const r = await bs(["list", "--json", "--cmd-max", "300", "--recent", "7d"], { host, signal, timeoutMs: 20_000 });
	if (r.code !== 0) return { sessions: [], error: (r.stderr || r.stdout).trim() || `babysit list failed (${r.code})` };
	try {
		return { sessions: JSON.parse(r.stdout) as BsSession[] };
	} catch {
		return { sessions: [], error: `unexpected babysit list output: ${r.stdout.slice(0, 200)}` };
	}
}

export async function sessionStatus(id: string, host: string, signal?: AbortSignal): Promise<{ session?: BsSession; error?: string; missing?: boolean }> {
	const r = await bs(["status", "-s", id, "--json"], { host, signal, timeoutMs: 20_000 });
	if (r.code !== 0) {
		const text = (r.stderr || r.stdout).trim();
		if (/no such session|not found|unknown session/i.test(text)) return { missing: true, error: text };
		return { error: text || `babysit status failed (${r.code})` };
	}
	try {
		const parsed = JSON.parse(r.stdout) as { session?: string; status?: BsSession; host?: string };
		const status = parsed.status ?? (parsed as unknown as BsSession);
		return { session: { ...status, id, ...(host !== LOCAL_HOST ? { host } : {}) } };
	} catch {
		return { error: `unexpected babysit status output: ${r.stdout.slice(0, 200)}` };
	}
}

/** Raw log bytes after `since` as text, with the offset where they end. */
export async function readLog(
	id: string,
	host: string,
	since: number,
	opts: { signal?: AbortSignal; maxBytes?: number; until?: number } = {},
): Promise<{ text: string; offset: number; done: boolean } | { error: string }> {
	const args = ["log", "-s", id, "--raw", "--json", "--since", String(since)];
	if (opts.until !== undefined) args.push("--until", String(opts.until));
	const r = await bs(args, { host, signal: opts.signal, timeoutMs: 30_000 });
	if (r.code !== 0) return { error: (r.stderr || r.stdout).trim() || `babysit log failed (${r.code})` };
	try {
		const parsed = JSON.parse(r.stdout) as { text: string; offset: number; done: boolean };
		return parsed;
	} catch {
		return { error: `unexpected babysit log output: ${r.stdout.slice(0, 200)}` };
	}
}

export function validateHost(host?: string): void {
	if (host && host !== LOCAL_HOST && (!/^(ts:\/\/)?[A-Za-z0-9][A-Za-z0-9_.@:[\]-]*$/.test(host) || host.startsWith("-"))) {
		throw new Error("Invalid host: use `local` or a tailnet host `ts://<name>`, not options or whitespace.");
	}
}

export function hostLabel(host: string | undefined): string {
	return !host || host === LOCAL_HOST ? "this machine" : host;
}

/** Whether `cmd` is a Claude agent session that babysit-app and this plugin drive (stream-json in and out). */
export function isClaudeAgentCommand(cmd: string[] | undefined): boolean {
	if (!cmd || cmd.length === 0) return false;
	const base = cmd[0].split("/").pop();
	if (base !== "claude") return false;
	const value = (flag: string) => {
		const i = cmd.indexOf(flag);
		if (i >= 0) return cmd[i + 1];
		return cmd.find((arg) => arg.startsWith(`${flag}=`))?.slice(flag.length + 1);
	};
	return (cmd.includes("-p") || cmd.includes("--print")) && value("--input-format") === "stream-json" && value("--output-format") === "stream-json";
}

/** Whether `cmd` is a pi agent session (`pi --mode rpc`). */
export function isPiAgentCommand(cmd: string[] | undefined): boolean {
	if (!cmd || cmd.length === 0) return false;
	if (cmd[0].split("/").pop() !== "pi") return false;
	const i = cmd.indexOf("--mode");
	return (i >= 0 && cmd[i + 1] === "rpc") || cmd.includes("--mode=rpc");
}
