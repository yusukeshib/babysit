import { expect, test } from "bun:test";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { simpleCommands, tuiAgentViolation } from "../src/guard";
import {
	budgetSoftViolation,
	budgetViolation,
	limitAction,
	limitsEnv,
	newTask,
	ratesFromResult,
	readLimits,
	readTranscript,
	timeWarningDue,
	weightedUnits,
} from "../src/limits";
import { resolveRunTimeout, resolveSendMode } from "../src/tools";
import { parseDuration, reapGraceMs } from "../src/util";

test("guard: interactive claude and pi are refused, one-shot and management calls allowed", () => {
	for (const command of ["claude", "claude --model haiku", "cd x && claude", "bash -c 'pi'", "FOO=1 env claude", "pi --model x"]) {
		expect(tuiAgentViolation(command)).not.toBeNull();
	}
	for (const command of ["claude -p hi", "claude --version", "claude plugin list", "pi -p hi", "pi --mode json x", "pi install npm:x", "echo claude", "ls"]) {
		expect(tuiAgentViolation(command)).toBeNull();
	}
	expect(tuiAgentViolation("babysit run -d -- claude -p --input-format stream-json")).toContain("babysit run");
	expect(tuiAgentViolation("babysit --host ts://h run -- pi --mode rpc")).toContain("babysit run");
	expect(simpleCommands("a 'b c' | d \"e\" > out; f")).toEqual([["a", "b c"], ["d", "e"], ["f"]]);
});

test("limits: env round trip, violations, soft guidance, hard stop after grace", () => {
	const env = limitsEnv({ budget: { maxTurns: 5, maxCost: 0.5 }, timeoutMs: 60_000, reapAfter: "30s" });
	const limits = readLimits(env);
	expect(limits.budget).toEqual({ maxTurns: 5, maxCost: 0.5 });
	expect(limits.timeoutMs).toBe(60_000);
	expect(limits.reapAfterMs).toBe(30_000);
	expect(readLimits({ ...env, BABYSIT_AGENT_REAP_AFTER: "none" }).reapAfterMs).toBeNull();
	expect(budgetViolation({ cost: 0, turns: 5, toolCallCount: 0, usageTokens: 0 }, limits.budget)).toContain("maxTurns");
	expect(budgetSoftViolation({ cost: 0, turns: 4, toolCallCount: 0, usageTokens: 0 }, limits.budget)).toContain("80%");

	const counters = newTask(undefined, 0, 0);
	counters.turns = 4;
	const soft = limitAction(counters, limits, 1_000, 10_000);
	expect(soft.kind).toBe("context");
	expect(limitAction(counters, limits, 1_100, 10_000).kind).toBe("none");
	counters.turns = 5;
	const hard = limitAction(counters, limits, 2_000, 10_000);
	expect(hard.kind === "context" && hard.text).toContain("Stop calling tools");
	expect(limitAction(counters, limits, 5_000, 10_000).kind).toBe("none");
	expect(limitAction(counters, limits, 12_000, 10_000).kind).toBe("stop");
});

test("limits: time warning window", () => {
	expect(timeWarningDue(100_000, 100_000, 79_000)).toBe(false);
	expect(timeWarningDue(100_000, 100_000, 81_000)).toBe(true);
	expect(timeWarningDue(100_000, 100_000, 100_001)).toBe(false);
});

test("limits: rates learned from a result reproduce its cost; transcript counts each message once", () => {
	const fixture = fs.readFileSync(path.join(import.meta.dir, "fixtures", "claude-two-tasks.jsonl"), "utf8");
	const results = fixture.split("\n").filter((l) => l.includes('"type":"result"')).map((l) => JSON.parse(l));
	const rates = ratesFromResult(results[1]);
	const usage = results[1].model_usage_since_last_result["claude-haiku-5-5"];
	const units = weightedUnits({ input: usage.inputTokens, output: usage.outputTokens, cacheRead: usage.cacheReadInputTokens, cacheWrite5m: 0, cacheWrite1h: usage.cacheCreationEphemeral1hInputTokens });
	expect(units * rates["claude-haiku-5-5"]).toBeCloseTo(usage.costUSD, 10);

	const dir = fs.mkdtempSync(path.join(os.tmpdir(), "claude-babysit-transcript-"));
	const transcript = path.join(dir, "t.jsonl");
	const message = (id: string) => JSON.stringify({ type: "assistant", message: { id, model: "claude-haiku-5-5", usage: { input_tokens: 10, output_tokens: 2, cache_read_input_tokens: 100, cache_creation_input_tokens: 0 } } });
	fs.writeFileSync(transcript, `${message("a")}\n${message("a")}\n${message("b")}\n`);
	const counters = newTask(undefined, 0, 0);
	counters.rates = rates;
	readTranscript(counters, transcript);
	expect(counters.turns).toBe(2);
	expect(counters.usageTokens).toBe(224);
	expect(counters.cost).toBeCloseTo(2 * (10 + 10 + 10) * rates["claude-haiku-5-5"], 12);
	fs.appendFileSync(transcript, `${message("c")}\n`);
	readTranscript(counters, transcript);
	expect(counters.turns).toBe(3);
});

test("tools: timeout and send-mode rules", () => {
	expect(resolveRunTimeout(undefined, false, false)).toBe("60s");
	expect(resolveRunTimeout(undefined, true, true)).toBe("15m");
	expect(resolveRunTimeout("none", true, false)).toBe("none");
	expect(() => resolveRunTimeout("none", false, true)).toThrow();
	expect(() => resolveRunTimeout("0s", false, false)).toThrow();
	expect(resolveSendMode("auto", false, false)).toEqual({ mode: "task" });
	expect(resolveSendMode("auto", true, false)).toEqual({ mode: "steer" });
	expect(resolveSendMode("task", true, false)).toEqual({ error: "busy" });
	expect(resolveSendMode("task", false, true)).toEqual({ error: "unsettled" });
	expect(parseDuration("10m")?.ms).toBe(600_000);
	expect(reapGraceMs("0")).toBeNull();
	expect(reapGraceMs("off")).toBeNull();
});
