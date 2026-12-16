// End-to-end harness: real babysit, real `pi --mode rpc` agents running this
// checkout's pi-babysit, and only the model replaced by the scripted fake
// provider (fake-provider.ts). Not shipped: package.json lists the published
// files explicitly.
//
// Each world is isolated by its own $HOME: babysit's registry (~/.babysit),
// pi's agent directory (~/.pi/agent) and pi-babysit's metadata (~/.pi-babysit)
// all live in a temporary directory, so tests never see the user's sessions.
// Every agent's pi is the one in node_modules (the version package-lock.json
// pins), launched by a wrapper that loads only pi-babysit and the fake
// provider. Agents started by agents use the same wrapper ($PI_BABYSIT_BIN).
import { chmodSync, mkdirSync, mkdtempSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import type { FakeStep } from "./fake-provider.ts";

const PI_DIR = path.resolve(import.meta.dir, "..");
const PI_CLI = path.join(PI_DIR, "node_modules", "@earendil-works", "pi-coding-agent", "dist", "bundle", "cli.js");

export interface RegistryRecord {
	id: string;
	parent?: string | null;
	state: string;
	alive?: boolean;
	exit_code?: number | null;
	last_change?: string;
	cmd?: string[];
	/** What the session's program reports (`babysit activity`), while live. */
	activity?: "busy" | "idle";
}

export type RpcEvent = Record<string, any>;

export interface WorldOptions {
	/** Test-only override of the hard budget grace (PI_BABYSIT_TEST_BUDGET_GRACE_MS). */
	budgetGraceMs?: number;
}

export const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

export async function until<T>(probe: () => T | undefined | false, what: string | (() => string), timeoutMs = 30_000): Promise<T> {
	const end = Date.now() + timeoutMs;
	for (;;) {
		const value = probe();
		if (value !== undefined && value !== false) return value as T;
		if (Date.now() > end) throw new Error(`timed out after ${timeoutMs} ms waiting for ${typeof what === "string" ? what : what()}`);
		await sleep(100);
	}
}

/** Text of a tool result or message content. */
export function contentText(content: unknown): string {
	if (typeof content === "string") return content;
	if (!Array.isArray(content)) return "";
	return content.filter((block) => block?.type === "text").map((block) => block.text as string).join("\n");
}

export class World {
	readonly root: string;
	readonly home: string;
	readonly fakeDir: string;
	readonly wrapper: string;
	readonly env: NodeJS.ProcessEnv;
	readonly babysit: string;
	private scriptMap: Record<string, FakeStep[]> = {};
	private rpcCounter = 0;

	constructor(options: WorldOptions = {}) {
		this.babysit = process.env.PI_BABYSIT_CLI ?? "babysit";
		const version = spawnSync(this.babysit, ["--version"], { encoding: "utf8" });
		if (version.status !== 0) throw new Error("babysit is required for the end-to-end tests");
		this.root = mkdtempSync(path.join(tmpdir(), "pi-e2e-"));
		this.home = path.join(this.root, "home");
		this.fakeDir = path.join(this.root, "fake");
		mkdirSync(this.home, { recursive: true });
		mkdirSync(path.join(this.fakeDir, "gates"), { recursive: true });
		this.wrapper = path.join(this.root, "pi");
		writeFileSync(
			this.wrapper,
			[
				"#!/bin/sh",
				`exec node ${JSON.stringify(PI_CLI)} --no-extensions --no-skills --no-prompt-templates --no-context-files ` +
				`-e ${JSON.stringify(path.join(PI_DIR, "index.ts"))} -e ${JSON.stringify(path.join(import.meta.dir, "fake-provider.ts"))} ` +
				`--provider fake --model scripted "$@"`,
				"",
			].join("\n"),
		);
		chmodSync(this.wrapper, 0o755);
		this.writeScripts();
		const env: NodeJS.ProcessEnv = {
			...process.env,
			HOME: this.home,
			PI_OFFLINE: "1",
			PI_FAKE_DIR: this.fakeDir,
			PI_BABYSIT_BIN: this.wrapper,
			PI_BABYSIT_CLI: this.babysit,
		};
		// Agents started here carry only what their launcher hands them.
		for (const name of Object.keys(env)) {
			if (/^PI_BABYSIT_(SUBAGENT|REAP_AFTER|TIMEOUT|MAX_|TEST_)/.test(name) || name === "PI_CODING_AGENT_DIR") delete env[name];
		}
		delete env.BABYSIT_DIR;
		delete env.BABYSIT_NAMESPACE;
		if (options.budgetGraceMs !== undefined) env.PI_BABYSIT_TEST_BUDGET_GRACE_MS = String(options.budgetGraceMs);
		this.env = env;
	}

	/** Add or replace scripts; agents read them at every model call. */
	scripts(scripts: Record<string, FakeStep[]>): void {
		Object.assign(this.scriptMap, scripts);
		this.writeScripts();
	}

	private writeScripts(): void {
		const file = path.join(this.fakeDir, "scripts.json");
		writeFileSync(`${file}.tmp`, JSON.stringify(this.scriptMap));
		renameSync(`${file}.tmp`, file);
	}

	openGate(name: string): void {
		writeFileSync(path.join(this.fakeDir, "gates", name), "");
	}

	bs(args: string[]): { code: number; stdout: string; stderr: string } {
		const result = spawnSync(this.babysit, args, { env: this.env, encoding: "utf8", timeout: 30_000, maxBuffer: 64 * 1024 * 1024 });
		return { code: result.status ?? -1, stdout: result.stdout ?? "", stderr: result.stderr ?? "" };
	}

	/** Start a top-level agent (no parent) as a user would; returns its babysit id. */
	startAgent(name: string, env: Record<string, string> = {}): string {
		const id = `${name}-${randomBytes(3).toString("hex")}`;
		const args = ["run", "-d", "--no-tty", "--json", "--no-parent", "--id", id, "--cwd", this.root, "--timeout", "10m"];
		for (const [key, value] of Object.entries(env)) args.push("--env", `${key}=${value}`);
		args.push("--", this.wrapper, "--mode", "rpc");
		const result = this.bs(args);
		if (result.code !== 0) throw new Error(`babysit run failed: ${result.stderr || result.stdout}`);
		return id;
	}

	list(): RegistryRecord[] {
		const result = this.bs(["list", "--json"]);
		if (result.code !== 0) throw new Error(`babysit list failed: ${result.stderr}`);
		return JSON.parse(result.stdout) as RegistryRecord[];
	}

	/** The registry record whose id is `id`, or the only one starting with `prefix-`. */
	record(idOrName: string): RegistryRecord | undefined {
		const records = this.list();
		return records.find((record) => record.id === idOrName) ??
			records.find((record) => record.id.startsWith(`${idOrName}-`) && /^[0-9a-f]{6}$/.test(record.id.slice(idOrName.length + 1)));
	}

	/** Babysit id of the session an agent started with `name`. */
	async idOf(name: string, timeoutMs = 30_000): Promise<string> {
		return (await until(() => this.record(name), `a session named ${name}`, timeoutMs)).id;
	}

	/** Every JSON line of a session's output. */
	events(id: string): RpcEvent[] {
		const result = this.bs(["log", "-s", id, "--raw"]);
		const events: RpcEvent[] = [];
		for (const line of result.stdout.split("\n")) {
			if (!line.startsWith("{")) continue;
			try {
				events.push(JSON.parse(line));
			} catch {
				// A line still being written.
			}
		}
		return events;
	}

	send(id: string, command: Record<string, unknown>): void {
		const result = this.bs(["send", "-s", id, "--", JSON.stringify(command)]);
		if (result.code !== 0) throw new Error(`babysit send failed: ${result.stderr || result.stdout}`);
	}

	/** Send an RPC command and return its response's data. */
	async rpc(id: string, command: Record<string, unknown>, timeoutMs = 15_000): Promise<any> {
		const rpcId = `e2e-${++this.rpcCounter}`;
		this.send(id, { ...command, id: rpcId });
		const response = await until(
			() => this.events(id).find((event) => event.type === "response" && event.id === rpcId),
			`the response to ${JSON.stringify(command)} from ${id}`,
			timeoutMs,
		);
		if (!response.success) throw new Error(`${command.type} failed: ${JSON.stringify(response)}`);
		return response.data;
	}

	/** Number of settled tasks in a session's log. */
	settledCount(id: string): number {
		return this.events(id).filter((event) => event.type === "agent_settled").length;
	}

	/** Wait until a session has settled `count` tasks. */
	async settled(id: string, count = 1, timeoutMs = 30_000): Promise<void> {
		await until(() => this.settledCount(id) >= count, `${id} to settle ${count} task(s)`, timeoutMs);
	}

	/** Prompt a top-level agent with a script and wait until that task settles. */
	async prompt(id: string, script: string, timeoutMs = 30_000): Promise<void> {
		const before = this.settledCount(id);
		await this.rpc(id, { type: "prompt", message: `FAKE_SCRIPT:${script}` });
		await this.settled(id, before + 1, timeoutMs);
	}

	/** Text results of every finished call of `tool` in a session's log, in order. */
	toolResults(id: string, tool: string): string[] {
		return this.events(id)
			.filter((event) => event.type === "tool_execution_end" && event.toolName === tool)
			.map((event) => contentText(event.result?.content));
	}

	/** Session totals an agent reports (get_session_stats). */
	async totals(id: string): Promise<{ input: number; output: number; cacheRead: number; cacheWrite: number; total: number; cost: number }> {
		const data = await this.rpc(id, { type: "get_session_stats" });
		return { ...data.tokens, cost: data.cost };
	}

	/** Kill every running session in this world and remove it. */
	close(): void {
		try {
			for (const record of this.list()) {
				if (record.state === "running") this.bs(["kill", "-s", record.id]);
			}
		} catch {
			// Best effort.
		}
		if (!process.env.PI_E2E_KEEP) rmSync(this.root, { recursive: true, force: true });
	}
}
