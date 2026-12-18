/**
 * The babysit MCP server (stdio, newline-delimited JSON-RPC): the five tools
 * and the poller that queues notifications for the hooks to deliver. Claude
 * Code starts it as a direct child, so its parent pid names the Claude
 * process whose state directory it shares with the hooks (state.ts).
 */
import * as path from "node:path";
import * as readline from "node:readline";
import { TOOLS } from "./schemas";
import { removeStaleStates, stateDirFor, writeAtomic } from "./state";
import { BabysitTools, type ToolResult } from "./tools";

const PROTOCOL_VERSION = "2025-06-18";
const POLL_INTERVAL_MS = 1_500;
const VERSION = "0.55.0";

function send(message: unknown): void {
	process.stdout.write(`${JSON.stringify(message)}\n`);
}

async function main(): Promise<void> {
	removeStaleStates();
	const stateDir = stateDirFor(process.ppid);
	if (!stateDir) throw new Error(`cannot identify the Claude process (parent pid ${process.ppid})`);
	writeAtomic(path.join(stateDir, "mcp.pid"), String(process.pid));
	const tools = new BabysitTools({ stateDir, ownSessionId: process.env.BABYSIT_SESSION_ID || undefined, cwd: process.cwd() });
	const calls = new Map<string | number, AbortController>();
	const handlers: Record<string, (params: Record<string, unknown>, signal: AbortSignal) => Promise<ToolResult>> = {
		babysit_run: (p, s) => tools.run(p, s),
		babysit_check: (p, s) => tools.check(p, s),
		babysit_send: (p, s) => tools.send(p, s),
		babysit_wait: (p, s) => tools.wait(p, s),
		babysit_kill: (p, s) => tools.kill(p, s),
	};

	let polling = false;
	const timer = setInterval(() => {
		if (polling) return;
		polling = true;
		void tools.poll().catch(() => 0).finally(() => {
			polling = false;
		});
	}, POLL_INTERVAL_MS);

	const rl = readline.createInterface({ input: process.stdin });
	rl.on("line", (line) => {
		let message: { id?: string | number; method?: string; params?: any };
		try {
			message = JSON.parse(line);
		} catch {
			send({ jsonrpc: "2.0", id: null, error: { code: -32700, message: "Parse error" } });
			return;
		}
		const { id, method, params } = message;
		switch (method) {
			case "initialize":
				send({
					jsonrpc: "2.0",
					id,
					result: {
						protocolVersion: typeof params?.protocolVersion === "string" ? params.protocolVersion : PROTOCOL_VERSION,
						capabilities: { tools: {} },
						serverInfo: { name: "babysit", version: VERSION },
						instructions:
							"babysit supervises shell commands and Claude agent sessions. Use babysit_run for long or background commands and for agents (profile: \"subagent\"); after a background start, end your turn: a notification wakes you.",
					},
				});
				return;
			case "ping":
				send({ jsonrpc: "2.0", id, result: {} });
				return;
			case "tools/list":
				send({ jsonrpc: "2.0", id, result: { tools: TOOLS } });
				return;
			case "tools/call": {
				const handler = handlers[String(params?.name)];
				if (!handler) {
					send({ jsonrpc: "2.0", id, result: { content: [{ type: "text", text: `Unknown tool ${params?.name}` }], isError: true } });
					return;
				}
				const controller = new AbortController();
				if (id !== undefined) calls.set(id, controller);
				void handler(params?.arguments ?? {}, controller.signal)
					.then((result) => send({ jsonrpc: "2.0", id, result: { content: result.content, isError: result.isError === true } }))
					.catch((error) => send({ jsonrpc: "2.0", id, result: { content: [{ type: "text", text: error instanceof Error ? error.message : String(error) }], isError: true } }))
					.finally(() => {
						if (id !== undefined) calls.delete(id);
					});
				return;
			}
			case "notifications/cancelled":
				calls.get(params?.requestId)?.abort();
				return;
			default:
				if (id !== undefined && method !== undefined && !method.startsWith("notifications/")) {
					send({ jsonrpc: "2.0", id, error: { code: -32601, message: `Method not found: ${method}` } });
				}
		}
	});
	// The quit cleanup runs in the SessionEnd hook (Claude Code stops its MCP
	// servers first); a closed stdin only ends this server.
	rl.on("close", () => {
		clearInterval(timer);
		process.exit(0);
	});
}

main().catch((error) => {
	process.stderr.write(`babysit MCP server: ${error instanceof Error ? error.stack : String(error)}\n`);
	process.exit(1);
});
