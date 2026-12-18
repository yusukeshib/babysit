/**
 * Reads a Claude agent's stream-json output (`claude -p --input-format
 * stream-json --output-format stream-json --verbose --replay-user-messages`,
 * as babysit logs it) incrementally into what the tools need: whether the
 * agent is busy, its tool calls, and the end of each task with its answer and
 * usage.
 *
 * - A run starts with `system/init`. A message written to the agent's stdin is
 *   replayed (`isReplay: true`) when Claude accepts it: the first one of a run
 *   started it, a later one is steering that joins the run.
 * - A run ends with a `result` line (`subtype` success or an error;
 *   `error_during_execution` after an interrupt).
 * - A run that ends right after starting a background process
 *   (`babysit_run` returned "Process started (id: X). [notify-on-exit]" and no
 *   later wait or kill collected X) is parked: the process-exit notification
 *   wakes the agent (a run without a message) and that run continues the same
 *   task. A task ends at its first result that is not parked.
 */
import { type UsageTotals, zeroUsage } from "./state";

export const NOTIFY_MARKER = "[notify-on-exit]";
const PROCESS_START = /^Process started \(id: ([^)]+)\)\. \[notify-on-exit\]/;
const PROCESS_END = /(completed successfully|exited with code|worker-dead|Killed |has no live babysit worker|killed)/;
/** The first line of a message from an agent (pi-babysit's sender line). */
export const SENDER_LINE_PATTERN = /^Message from agent "(?:[^"\\]|\\.)*" \(host [^,]*, session [^)]*\):$/;

export interface ToolCall {
	offset: number;
	summary: string;
}

export interface TaskEnd {
	/** Offset of the line that started the task (its message, or the run's init). */
	start: number;
	/** Offset just after the result line. */
	end: number;
	/** Sender line of the message that started the task (undefined: no sender line, such as a human). */
	sender?: string;
	/** Whether the task was started by a message at all. */
	byMessage: boolean;
	ok: boolean;
	subtype: string;
	interrupted: boolean;
	parked: boolean;
	text: string;
	turns: number;
	settledAt?: number;
	/** Cumulative usage of the agent process at this result. */
	cumulative: UsageTotals;
	/** Usage of this run alone. */
	run: UsageTotals;
}

interface OpenRun {
	start: number;
	messages: number;
	assistantIds: Set<string>;
	lastText: string;
	parked: Map<string, number>;
}

type Json = Record<string, unknown>;

function usageOfModels(models: unknown): UsageTotals {
	const totals = zeroUsage();
	if (!models || typeof models !== "object") return totals;
	for (const value of Object.values(models as Record<string, Json>)) {
		const n = (key: string) => (typeof value?.[key] === "number" ? (value[key] as number) : 0);
		totals.input += n("inputTokens");
		totals.output += n("outputTokens");
		totals.cacheRead += n("cacheReadInputTokens");
		totals.cacheWrite += n("cacheCreationInputTokens");
		totals.cost += n("costUSD");
	}
	return totals;
}

function textOfContent(content: unknown): string {
	if (typeof content === "string") return content;
	if (!Array.isArray(content)) return "";
	return content
		.filter((part): part is { type: string; text: string } => Boolean(part && typeof part === "object" && (part as Json).type === "text" && typeof (part as Json).text === "string"))
		.map((part) => part.text)
		.join("");
}

/** The tool's own name for an MCP tool name such as `mcp__plugin_babysit_babysit__babysit_run`. */
export function shortToolName(name: string): string {
	const match = /__([^_].*)$/.exec(name);
	return name.startsWith("mcp__") && match ? match[1].replace(/^.*__/, "") : name;
}

export function summarizeToolCall(name: string, input: unknown): string {
	const short = shortToolName(name);
	const args = input && typeof input === "object" ? (input as Json) : {};
	const pick = ["description", "command", "file_path", "path", "pattern", "query", "url", "id", "task", "prompt"].find((key) => typeof args[key] === "string");
	const detail = pick ? String(args[pick]).replace(/\s+/g, " ") : "";
	return detail ? `${short}: ${detail.length > 100 ? `${detail.slice(0, 99)}…` : detail}` : short;
}

export class AgentLog {
	/** Bytes consumed (complete lines only). */
	offset = 0;
	private partial = "";
	results: TaskEnd[] = [];
	toolCalls: ToolCall[] = [];
	toolCallTotal = 0;
	model?: string;
	sessionId?: string;
	/** MCP servers from the latest init (name → status). */
	mcpServers: Record<string, string> = {};
	plugins: string[] = [];
	initSeen = false;
	private run?: OpenRun;
	private task?: { start: number; sender?: string; byMessage: boolean; turns: number };
	private toolNames = new Map<string, string>();
	/** Last assistant text (diagnostics for an agent that died). */
	lastText = "";
	/** Non-JSON output lines (Claude's stderr, errors), newest last. */
	otherLines: string[] = [];
	/** Offset of the latest accepted message (replayed user line). */
	lastMessageOffset?: number;

	/** Bytes of the unfinished last line held back. */
	get pendingBytes(): number {
		return Buffer.byteLength(this.partial);
	}

	/** Whether a run is in progress (a message was accepted and its result has not come). */
	get busy(): boolean {
		return this.run !== undefined;
	}

	/** Whether the latest run ended parked (the task waits for a background process). */
	get parked(): boolean {
		const last = this.results.at(-1);
		return !this.busy && last?.parked === true;
	}

	/** Feed log text that starts at byte `start` (must equal the end of what was fed before). */
	feed(text: string, start: number = this.offset + Buffer.byteLength(this.partial)): void {
		if (start !== this.offset + Buffer.byteLength(this.partial)) {
			// A gap (the reader skipped): drop the partial line.
			this.partial = "";
			this.offset = start;
		}
		let data = this.partial + text;
		let lineStart = this.offset;
		for (;;) {
			const newline = data.indexOf("\n");
			if (newline < 0) break;
			const line = data.slice(0, newline);
			data = data.slice(newline + 1);
			const end = lineStart + Buffer.byteLength(line) + 1;
			this.line(line, lineStart, end);
			lineStart = end;
		}
		this.offset = lineStart;
		this.partial = data;
	}

	private line(raw: string, start: number, end: number): void {
		const line = raw.replace(/\r$/, "");
		if (!line.startsWith("{")) {
			const trimmed = line.replace(/\x1b\[[0-9;?]*[A-Za-z]/g, "").replace(/\x1b_[^\x1b]*\x1b\\/g, "").trim();
			if (trimmed) {
				this.otherLines.push(trimmed);
				if (this.otherLines.length > 20) this.otherLines.shift();
			}
			return;
		}
		let event: Json;
		try {
			event = JSON.parse(line) as Json;
		} catch {
			return;
		}
		switch (event.type) {
			case "system":
				if (event.subtype === "init") {
					this.initSeen = true;
					if (typeof event.model === "string") this.model = event.model;
					if (typeof event.session_id === "string") this.sessionId = event.session_id;
					if (Array.isArray(event.mcp_servers)) {
						this.mcpServers = {};
						for (const server of event.mcp_servers as Json[]) {
							if (typeof server?.name === "string") this.mcpServers[server.name] = String(server.status ?? "");
						}
					}
					if (Array.isArray(event.plugins)) {
						this.plugins = (event.plugins as Json[]).map((plugin) => String(plugin?.name ?? plugin)).filter(Boolean);
					}
					this.run ??= { start, messages: 0, assistantIds: new Set(), lastText: "", parked: new Map() };
				}
				return;
			case "user": {
				const message = event.message as Json | undefined;
				const content = message?.content;
				if (event.isReplay === true) {
					this.lastMessageOffset = start;
					this.run ??= { start, messages: 0, assistantIds: new Set(), lastText: "", parked: new Map() };
					this.run.messages++;
					if (this.run.messages === 1) {
						// A message that starts a run starts a task.
						const text = textOfContent(content);
						const first = text.split("\n", 1)[0];
						this.task = { start, sender: SENDER_LINE_PATTERN.test(first) ? first : undefined, byMessage: true, turns: 0 };
						this.run.parked.clear();
					}
					return;
				}
				if (Array.isArray(content)) {
					for (const part of content as Json[]) {
						if (part?.type !== "tool_result" || typeof part.tool_use_id !== "string") continue;
						const name = this.toolNames.get(part.tool_use_id);
						if (!name || !this.run) continue;
						const text = textOfContent(part.content);
						if (name === "babysit_run") {
							const match = PROCESS_START.exec(text);
							if (match) this.run.parked.set(match[1], (this.run.parked.get(match[1]) ?? 0) + 1);
						} else if (name === "babysit_wait" || name === "babysit_kill") {
							for (const id of [...this.run.parked.keys()]) {
								if (text.includes(id) && PROCESS_END.test(text)) this.run.parked.delete(id);
							}
						}
					}
				}
				return;
			}
			case "assistant": {
				const message = event.message as Json | undefined;
				if (!message) return;
				this.run ??= { start, messages: 0, assistantIds: new Set(), lastText: "", parked: new Map() };
				const id = typeof message.id === "string" ? message.id : String(start);
				if (!this.run.assistantIds.has(id)) {
					this.run.assistantIds.add(id);
					if (this.task) this.task.turns++;
				}
				if (typeof message.model === "string") this.model = message.model;
				if (Array.isArray(message.content)) {
					for (const part of message.content as Json[]) {
						if (part?.type === "tool_use" && typeof part.name === "string") {
							if (typeof part.id === "string") this.toolNames.set(part.id, shortToolName(part.name));
							this.toolCalls.push({ offset: start, summary: summarizeToolCall(part.name, part.input) });
							this.toolCallTotal++;
							if (this.toolCalls.length > 500) this.toolCalls.splice(0, this.toolCalls.length - 500);
						} else if (part?.type === "text" && typeof part.text === "string" && part.text.trim()) {
							this.run.lastText = part.text;
							this.lastText = part.text;
						}
					}
				}
				return;
			}
			case "result": {
				const run = this.run ?? { start, messages: 0, assistantIds: new Set<string>(), lastText: "", parked: new Map<string, number>() };
				const subtype = typeof event.subtype === "string" ? event.subtype : "unknown";
				const interrupted = subtype === "error_during_execution";
				const ok = event.is_error !== true && subtype === "success";
				const parked = ok && run.parked.size > 0;
				const task = this.task ?? { start: run.start, byMessage: false, turns: run.assistantIds.size };
				const resultText = typeof event.result === "string" ? event.result : "";
				const errors = Array.isArray(event.errors) ? (event.errors as unknown[]).map(String).join("\n") : "";
				const writtenAt = typeof event.written_at === "string" ? Date.parse(event.written_at) : NaN;
				this.results.push({
					start: task.start,
					end,
					sender: task.sender,
					byMessage: task.byMessage,
					ok,
					subtype,
					interrupted,
					parked,
					text: resultText || run.lastText || errors,
					turns: task.turns,
					settledAt: Number.isFinite(writtenAt) ? writtenAt : undefined,
					cumulative: usageOfModels(event.modelUsage),
					run: usageOfModels(event.model_usage_since_last_result),
				});
				if (this.results.length > 200) this.results.splice(0, this.results.length - 200);
				// A parked run keeps its task open for the run its notification wakes.
				if (!parked) this.task = undefined;
				this.run = undefined;
				return;
			}
			default:
				return;
		}
	}

	/** The first task end after `offset` that is not parked (the answer to a message sent at `offset`). */
	settledAfter(offset: number): TaskEnd | undefined {
		return this.results.find((result) => result.end > offset && !result.parked);
	}

	/** The latest settled task. */
	latestSettled(): TaskEnd | undefined {
		for (let i = this.results.length - 1; i >= 0; i--) if (!this.results[i].parked) return this.results[i];
		return undefined;
	}

	/** Tool calls since `offset`. */
	toolCallsSince(offset: number): ToolCall[] {
		return this.toolCalls.filter((call) => call.offset >= offset);
	}

	/** Cumulative usage at the latest result. */
	cumulativeUsage(): UsageTotals {
		return this.results.at(-1)?.cumulative ?? zeroUsage();
	}
}

/** Parse a whole log text (tests). */
export function parseLog(text: string): AgentLog {
	const log = new AgentLog();
	log.feed(text, 0);
	return log;
}
