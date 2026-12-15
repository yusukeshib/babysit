// A scripted model provider for the end-to-end tests (e2e.ts): a pi
// extension that registers provider "fake" with one model, "scripted", whose
// replies follow a script instead of calling a model service. Not shipped:
// package.json lists the published files explicitly.
//
// Scripts live in $PI_FAKE_DIR/scripts.json, `{ [name]: Step[] }`, read at
// every model call, so a test can add scripts while agents run. A task (or
// prompt) selects one with a line `FAKE_SCRIPT:<name>` at its start, after the
// sender line pi-babysit puts first. The model's n-th reply after the latest
// such message is step n; steering and notification messages in between do
// not count. Past the last step, a step with `repeat: true` repeats forever (a
// model that ignores every steering message); otherwise the reply is a short
// "script finished" text.
//
// Every reply reports the step's usage (default USAGE), so cost and token
// totals are exact and known to the test.
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { createAssistantMessageEventStream } from "@earendil-works/pi-ai";
import { existsSync, readFileSync } from "node:fs";
import path from "node:path";

export interface FakeUsage {
	input?: number;
	output?: number;
	cacheRead?: number;
	cacheWrite?: number;
	cost?: number;
}

export interface FakeStep {
	/** Text of the reply (before any tool calls). */
	text?: string;
	/** Tool calls of the reply, in order. */
	tools?: { name: string; args: Record<string, unknown> }[];
	usage?: FakeUsage;
	/** Wait this long before replying. */
	delayMs?: number;
	/** Wait until $PI_FAKE_DIR/gates/<gate> exists before replying. */
	gate?: string;
	/** As the last step: repeat it forever. */
	repeat?: boolean;
}

export const USAGE: Required<FakeUsage> = { input: 100, output: 10, cacheRead: 0, cacheWrite: 0, cost: 0.0625 };

const MARKER = /^(?:Message from [^\n]*\n\n)?FAKE_SCRIPT:([\w.-]+)/;

type Block = { type: string; text?: string };
type TranscriptMessage = { role: string; content?: string | Block[] };

function textOf(message: TranscriptMessage): string {
	if (typeof message.content === "string") return message.content;
	return (message.content ?? []).filter((block) => block.type === "text").map((block) => block.text ?? "").join("\n");
}

/** The script name and the step index for a transcript, or undefined without a script. */
export function scriptPosition(messages: TranscriptMessage[]): { name: string; step: number } | undefined {
	for (let index = messages.length - 1; index >= 0; index--) {
		const message = messages[index];
		if (message.role !== "user") continue;
		const name = MARKER.exec(textOf(message))?.[1];
		if (!name) continue;
		const step = messages.slice(index + 1).filter((later) => later.role === "assistant").length;
		return { name, step };
	}
	return undefined;
}

function sleep(ms: number, signal?: AbortSignal): Promise<void> {
	return new Promise((resolve) => {
		const timer = setTimeout(resolve, ms);
		signal?.addEventListener("abort", () => {
			clearTimeout(timer);
			resolve();
		}, { once: true });
	});
}

function stepFor(dir: string, position: { name: string; step: number } | undefined): FakeStep {
	if (!position) return { text: "fake: no FAKE_SCRIPT line in this task" };
	let scripts: Record<string, FakeStep[]>;
	try {
		scripts = JSON.parse(readFileSync(path.join(dir, "scripts.json"), "utf8"));
	} catch (error) {
		return { text: `fake: cannot read scripts: ${error}` };
	}
	const steps = scripts[position.name];
	if (!steps || steps.length === 0) return { text: `fake: no script ${position.name}` };
	if (position.step < steps.length) return steps[position.step];
	const last = steps[steps.length - 1];
	return last.repeat ? last : { text: `fake: script ${position.name} finished` };
}

export default function (pi: ExtensionAPI) {
	const dir = process.env.PI_FAKE_DIR;
	if (!dir) throw new Error("fake-provider: PI_FAKE_DIR is not set");
	let calls = 0;
	pi.registerProvider("fake", {
		baseUrl: "http://fake.invalid",
		apiKey: "fake-key",
		api: "fake-scripted",
		models: [{
			id: "scripted",
			name: "Scripted fake",
			reasoning: false,
			input: ["text"],
			cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
			contextWindow: 1_000_000,
			maxTokens: 100_000,
		}],
		streamSimple(model, context, options) {
			const stream = createAssistantMessageEventStream();
			const call = ++calls;
			const message = {
				role: "assistant" as const,
				content: [] as Array<Record<string, unknown>>,
				api: model.api,
				provider: model.provider,
				model: model.id,
				usage: {
					input: 0,
					output: 0,
					cacheRead: 0,
					cacheWrite: 0,
					totalTokens: 0,
					cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
				},
				stopReason: "stop" as string,
				timestamp: Date.now(),
			};
			const signal = options?.signal;
			const aborted = () => {
				const result = { ...message, stopReason: "aborted", errorMessage: "aborted" };
				stream.push({ type: "error", reason: "aborted", error: result } as never);
				stream.end(result as never);
			};
			void (async () => {
				const step = stepFor(dir, scriptPosition(context.messages as TranscriptMessage[]));
				if (step.delayMs) await sleep(step.delayMs, signal);
				if (step.gate) {
					const gate = path.join(dir, "gates", step.gate);
					while (!existsSync(gate) && !signal?.aborted) await sleep(50, signal);
				}
				if (signal?.aborted) return aborted();
				const partial = () => ({ ...message, content: [...message.content] }) as never;
				stream.push({ type: "start", partial: partial() } as never);
				if (step.text !== undefined) {
					const index = message.content.length;
					message.content.push({ type: "text", text: "" });
					stream.push({ type: "text_start", contentIndex: index, partial: partial() } as never);
					message.content[index] = { type: "text", text: step.text };
					stream.push({ type: "text_delta", contentIndex: index, delta: step.text, partial: partial() } as never);
					stream.push({ type: "text_end", contentIndex: index, content: step.text, partial: partial() } as never);
				}
				for (const [n, tool] of (step.tools ?? []).entries()) {
					const index = message.content.length;
					const toolCall = { type: "toolCall", id: `fake-${process.pid}-${call}-${n}`, name: tool.name, arguments: tool.args };
					message.content.push(toolCall);
					stream.push({ type: "toolcall_start", contentIndex: index, partial: partial() } as never);
					stream.push({ type: "toolcall_delta", contentIndex: index, delta: JSON.stringify(tool.args), partial: partial() } as never);
					stream.push({ type: "toolcall_end", contentIndex: index, toolCall, partial: partial() } as never);
				}
				const usage = { ...USAGE, ...step.usage };
				message.usage = {
					input: usage.input,
					output: usage.output,
					cacheRead: usage.cacheRead,
					cacheWrite: usage.cacheWrite,
					totalTokens: usage.input + usage.output + usage.cacheRead + usage.cacheWrite,
					cost: { input: usage.cost, output: 0, cacheRead: 0, cacheWrite: 0, total: usage.cost },
				};
				message.stopReason = step.tools?.length ? "toolUse" : "stop";
				stream.push({ type: "done", reason: message.stopReason, message } as never);
				stream.end(message as never);
			})().catch((error) => {
				const result = { ...message, stopReason: "error", errorMessage: String(error) };
				stream.push({ type: "error", reason: "error", error: result } as never);
				stream.end(result as never);
			});
			return stream;
		},
	} as never);
}
