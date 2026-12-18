import { afterAll, expect, test } from "bun:test";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";

const root = fs.mkdtempSync(path.join(os.tmpdir(), "claude-babysit-hooks-"));
process.env.BABYSIT_CLAUDE_STATE_DIR = root;
// No babysit calls from the hooks under test.
const { BABYSIT_SESSION_ID: _ignored, ...baseEnv } = process.env;
const env: NodeJS.ProcessEnv = { ...baseEnv, CLAUDE_PID: String(process.pid) };
const { handleHook } = await import("../src/hook");
const { claimNotifications, queueNotification, readActivity, stateDirFor, writeMeta } = await import("../src/state");
const { readCounters } = await import("../src/limits");

afterAll(() => fs.rmSync(root, { recursive: true, force: true }));

function capture(fn: () => Promise<number>): Promise<{ code: number; out: string }> {
	const write = process.stdout.write.bind(process.stdout);
	let out = "";
	(process.stdout as any).write = (chunk: string) => {
		out += chunk;
		return true;
	};
	return fn().then(
		(code) => {
			(process.stdout as any).write = write;
			return { code, out };
		},
		(error) => {
			(process.stdout as any).write = write;
			throw error;
		},
	);
}

const dir = stateDirFor(process.pid)!;

test("activity: idle at start, busy on a prompt, idle at Stop", async () => {
	await capture(() => handleHook("SessionStart", { session_id: "s" }, env));
	expect(readActivity(dir)).toBe("idle");
	await capture(() => handleHook("UserPromptSubmit", { prompt: "x" }, env));
	expect(readActivity(dir)).toBe("busy");
	await capture(() => handleHook("Stop", {}, env));
	expect(readActivity(dir)).toBe("idle");
});

test("Stop delivers pending notifications by blocking once", async () => {
	queueNotification(dir, { content: "Process p completed successfully.", createdAt: Date.now() });
	const first = await capture(() => handleHook("Stop", {}, env));
	expect(JSON.parse(first.out)).toEqual({ decision: "block", reason: expect.stringContaining("Process p completed") });
	const second = await capture(() => handleHook("Stop", {}, env));
	expect(second.out).toBe("");
});

test("UserPromptSubmit adds pending notifications as context", async () => {
	queueNotification(dir, { content: "Agent a settled.", createdAt: Date.now() });
	const r = await capture(() => handleHook("UserPromptSubmit", { prompt: "hi" }, env));
	expect(JSON.parse(r.out).hookSpecificOutput.additionalContext).toContain("Agent a settled.");
	await capture(() => handleHook("Stop", {}, env));
});

test("PreToolUse refuses an interactive claude in Bash", async () => {
	const r = await capture(() => handleHook("PreToolUse", { tool_name: "Bash", tool_input: { command: "claude" } }, env));
	expect(JSON.parse(r.out).hookSpecificOutput.permissionDecision).toBe("deny");
	const ok = await capture(() => handleHook("PreToolUse", { tool_name: "Bash", tool_input: { command: "claude -p hi" } }, env));
	expect(ok.out).toBe("");
});

test("the waiter exits 2 with a notification; a newer waiter replaces an older one", async () => {
	const older = handleHook("PostToolUse", {}, env);
	await Bun.sleep(100);
	const newer = handleHook("PostToolUse", {}, env);
	await Bun.sleep(100);
	expect(await older).toBe(0);
	queueNotification(dir, { content: "woken", createdAt: Date.now() });
	expect(await newer).toBe(2);
	expect(claimNotifications(dir)).toEqual([]);
});

test("agent: counters reset per task, soft guidance, hard stop after the grace", async () => {
	const agentEnv = { ...env, BABYSIT_SUBAGENT: "1", BABYSIT_AGENT_MAX_TOOL_CALLS: "5", BABYSIT_AGENT_REAP_AFTER: "none", BABYSIT_AGENT_TEST_GRACE_MS: "0" };
	await capture(() => handleHook("Stop", {}, agentEnv));
	await capture(() => handleHook("UserPromptSubmit", { prompt: "task" }, agentEnv));
	expect(readCounters(dir)?.toolCalls).toBe(0);
	for (let i = 0; i < 3; i++) {
		const r = await capture(() => handleHook("AgentPostToolUse", { tool_name: "Bash" }, agentEnv));
		expect(r.out).toBe("");
	}
	const r3 = await capture(() => handleHook("AgentPostToolUse", { tool_name: "Bash" }, agentEnv));
	expect(JSON.parse(r3.out).hookSpecificOutput.additionalContext).toContain("Wrap up");
	const hard = await capture(() => handleHook("AgentPostToolUse", { tool_name: "Bash" }, agentEnv));
	expect(JSON.parse(hard.out).hookSpecificOutput.additionalContext).toContain("Stop calling tools");
	const pre = await capture(() => handleHook("AgentPreToolUse", { tool_name: "Bash" }, agentEnv));
	expect(JSON.parse(pre.out).continue).toBe(false);
	// Steering (a prompt while busy) keeps the task's counters.
	await capture(() => handleHook("UserPromptSubmit", { prompt: "steer" }, agentEnv));
	expect(readCounters(dir)?.toolCalls).toBe(5);
	await capture(() => handleHook("Stop", {}, agentEnv));
	await capture(() => handleHook("UserPromptSubmit", { prompt: "next task" }, agentEnv));
	expect(readCounters(dir)?.toolCalls).toBe(0);
	await capture(() => handleHook("Stop", {}, agentEnv));
});

test("agent: Stop does not arm the reap while work it started is pending", async () => {
	writeMeta(dir, { id: "bg", babysitId: "bg-1", kind: "process", startedAt: Date.now() });
	const agentEnv = { ...env, BABYSIT_SUBAGENT: "1", BABYSIT_AGENT_REAP_AFTER: "1h" };
	await capture(() => handleHook("Stop", {}, agentEnv));
	expect(fs.existsSync(path.join(dir, "reaper"))).toBe(false);
	writeMeta(dir, { id: "bg", babysitId: "bg-1", kind: "process", startedAt: Date.now(), notified: true });
	await capture(() => handleHook("Stop", {}, agentEnv));
	expect(fs.existsSync(path.join(dir, "reaper"))).toBe(true);
	fs.rmSync(path.join(dir, "reaper"));
});
