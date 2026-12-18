import { expect, test } from "bun:test";
import * as fs from "node:fs";
import * as path from "node:path";
import { AgentLog, parseLog, shortToolName } from "../src/stream";

const fixture = (name: string) => fs.readFileSync(path.join(import.meta.dir, "fixtures", name), "utf8");

test("two tasks without replay: two settled results, cumulative and per-run usage", () => {
	const log = parseLog(fixture("claude-two-tasks.jsonl"));
	expect(log.results.length).toBe(2);
	expect(log.busy).toBe(false);
	const [first, second] = log.results;
	expect(first.ok).toBe(true);
	expect(first.text).toBe("done");
	expect(second.text).toBe("second");
	// total_cost_usd and modelUsage are cumulative; model_usage_since_last_result is per run.
	expect(second.cumulative.cost).toBeCloseTo(0.00528046, 8);
	expect(second.run.cost).toBeCloseTo(0.00033052, 8);
	expect(first.cumulative.cost + second.run.cost).toBeCloseTo(second.cumulative.cost, 8);
	expect(log.toolCallTotal).toBeGreaterThanOrEqual(3);
	expect(log.model).toBe("claude-haiku-5-5");
});

test("replayed messages: a task each, steering joins its run, an interrupt settles as interrupted", () => {
	const log = parseLog(fixture("claude-replay-steer-interrupt.jsonl"));
	expect(log.results.map((r) => r.subtype)).toEqual(["success", "success", "error_during_execution", "success"]);
	const [first, steered, interrupted, after] = log.results;
	expect(first.text).toBe("FIRST");
	expect(first.byMessage).toBe(true);
	// The steering message did not start a new task: one result for both messages.
	expect(steered.text).toContain("STEERED");
	expect(interrupted.interrupted).toBe(true);
	expect(interrupted.ok).toBe(false);
	expect(after.text).toBe("AFTER");
	expect(log.settledAfter(first.end)?.text).toContain("STEERED");
	expect(log.latestSettled()?.text).toBe("AFTER");
});

test("busy while a run is open; incremental feeding across chunk boundaries gives the same result", () => {
	const text = fixture("claude-replay-steer-interrupt.jsonl");
	const whole = parseLog(text);
	const log = new AgentLog();
	const bytes = Buffer.from(text);
	let busySeen = false;
	for (let i = 0; i < bytes.length; i += 777) {
		const chunk = bytes.subarray(i, i + 777).toString("utf8");
		// Feed only complete UTF-8 (the fixture is ASCII-heavy; skip if split).
		log.feed(chunk);
		if (log.busy) busySeen = true;
	}
	expect(busySeen).toBe(true);
	expect(log.results.map((r) => r.end)).toEqual(whole.results.map((r) => r.end));
	expect(log.offset).toBe(bytes.length);
});

const line = (value: unknown) => `${JSON.stringify(value)}\n`;
const init = line({ type: "system", subtype: "init", model: "m", mcp_servers: [{ name: "plugin:babysit:babysit", status: "connected" }] });
const replay = (text: string) => line({ type: "user", isReplay: true, message: { role: "user", content: [{ type: "text", text }] } });
const toolUse = (id: string, name: string, input: unknown) => line({ type: "assistant", message: { id: `msg-${id}`, content: [{ type: "tool_use", id, name, input }] } });
const toolResult = (id: string, text: string) => line({ type: "user", message: { role: "user", content: [{ type: "tool_result", tool_use_id: id, content: [{ type: "text", text }] }] } });
const say = (id: string, text: string) => line({ type: "assistant", message: { id, content: [{ type: "text", text }] } });
const result = (text: string) => line({ type: "result", subtype: "success", is_error: false, result: text });

test("a run that ends after a background start is parked; the woken run settles the task", () => {
	const sender = 'Message from agent "lead" (host ts://a, session s1):';
	const text =
		init + replay(`${sender}\n\nRun it`) +
		toolUse("t1", "mcp__plugin_babysit_babysit__babysit_run", { description: "x", command: "sleep 5" }) +
		toolResult("t1", "Process started (id: sleep-1). [notify-on-exit]\nDescription: x") +
		say("m2", "Waiting.") + result("Waiting.") +
		init + say("m3", "It finished: ok") + result("It finished: ok");
	const log = parseLog(text);
	expect(log.results.map((r) => r.parked)).toEqual([true, false]);
	const settled = log.settledAfter(0);
	expect(settled?.text).toBe("It finished: ok");
	expect(settled?.sender).toBe(sender);
	expect(settled?.byMessage).toBe(true);
	expect(log.mcpServers["plugin:babysit:babysit"]).toBe("connected");
});

test("a start collected by a later wait in the same run is not parked", () => {
	const text =
		init + replay("go") +
		toolUse("t1", "mcp__plugin_babysit_babysit__babysit_run", { command: "true" }) +
		toolResult("t1", "Process started (id: p). [notify-on-exit]") +
		toolUse("t2", "mcp__plugin_babysit_babysit__babysit_wait", { id: "p" }) +
		toolResult("t2", "Process p completed successfully after 1s.") +
		result("done");
	expect(parseLog(text).results[0].parked).toBe(false);
});

test("shortToolName", () => {
	expect(shortToolName("mcp__plugin_babysit_babysit__babysit_run")).toBe("babysit_run");
	expect(shortToolName("Bash")).toBe("Bash");
});
