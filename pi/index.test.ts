import { expect, test } from "bun:test";
import { visibleWidth } from "@earendil-works/pi-tui";
import {
	mkdirSync,
	mkdtempSync,
	readFileSync,
	readdirSync,
	rmSync,
	unlinkSync,
	utimesSync,
	writeFileSync,
} from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { isParked as selfReaperIsParked } from "./self-reap.ts";
import { ROOT_SESSION_FILE as GC_ROOT_SESSION_FILE } from "./gc.mjs";
import extension, {
	subagentReuseHint,
	activeToolsWithoutDirectBash,
	automaticNotificationGroup,
	joinsAutomaticNotificationGroup,
	babysitSpawnInstallHint,
	buildProcessCompletionMessage,
	buildSubagentDoneResult,
	buildSubagentExitDiagnostic,
	canRestoreNotificationAfterWait,
	claimFileOnce,
	clip,
	createSteeringTracker,
	interruptOnSteering,
	clipMultiWaitResult,
	deliverProcessCompletionMessage,
	gcBabysitRoots,
	isSettledSession,
	pollDeferredUntil,
	registryBackoffDelayMs,
	runGcWorker,
	isConfirmedTerminalState,
	isNotificationGroupReady,
	isSupportedBabysitVersion,
		normalizeSession,
	registryEventsArgs,
	lookUpSession,
	hostLabel,
	LOCAL_HOST,
	metadataRoot,
	GC_MODULE_IMPORTS,
	ROOT_SESSION_FILE,
	processRuntime,
	parseEvents,
	interruptionNote,
	unfinishedTaskState,
	parseRpcResponseBytes,
	prepareBabysitRunArguments,
	persistedSession,
	processSessionEnvironment,
	pruneTerminalSessionCache,
	readableLaunchCommand,
	resolveKillConfirmation,
	resolveProcessLifecycle,
	resolveRunTimeout,
	resolveSubagentSendMode,
	rpcResponsePattern,
	type ProcessCompletionNotice,
	shouldDeferCompletionNotification,
	shouldDeliverProcessCompletion,
	shouldDeliverSubagentCompletion,
	shouldInlineCompleteOutput,
	shouldKeepPolling,
	shouldKeepPollingAfterList,
	shouldTerminateSessionsOnShutdown,
	subagentBudgetSoftViolation,
	subagentBudgetViolation,
	subagentDeadline,
	agentGuidance,
	sessionTotalsOf,
	usageChargeDue,
	usageIncrease,
	subagentTimeNote,
	subagentTimeWarning,
	subagentTimeWarningDue,
	summarizeNotificationCommand,
	transitionWaitReservation,
	validateKillResponse,
	sessionPreview,
	activeSessions,
	sessionLink,
	sessionWidgetElapsed,
	sessionWidgetLines,
	sessionWidgetSummary,
	SESSION_WIDGET_MAX_ROWS,
	createSessionWidget,
	toolCallDuration,
	toolHeaderLine,
	babysitToolRenderers,
} from "./index.ts";

const tools = new Map<string, any>();
const hooks = new Map<string, any>();
let activeToolNames = ["read", "bash", "babysit_run", "write"];

extension({
	registerTool(tool: { name: string }) {
		tools.set(tool.name, tool);
	},
	on(name: string, handler: unknown) {
		hooks.set(name, handler);
	},
	sendMessage() {},
	getActiveTools() {
		return [...activeToolNames];
	},
	getThinkingLevel() {
		return "high";
	},
	setActiveTools(names: string[]) {
		activeToolNames = [...names];
	},
} as any);

const ctx = {
	hasUI: false,
	cwd: process.cwd(),
	sessionManager: {
		getSessionId: () => "test-session-id",
		getSessionFile: () => "/tmp/test-session.jsonl",
	},
	model: { provider: "test-provider", id: "test-model" },
	thinkingLevel: "high",
};
const interactiveCtx = {
	...ctx,
	hasUI: true,
	ui: {
		setStatus() {}, setWidget() {},
		theme: {
			fg: (_color: string, text: string) => text,
			bg: (_color: string, text: string) => text,
			bold: (text: string) => text,
		},
	},
};
let sequence = 0;

async function run(command: string, extras: Record<string, unknown> = {}) {
	const name = `log-test-${Date.now()}-${sequence++}`;
	return tools.get("babysit_run").execute(
		name,
		{ name, command, description: "Run test command", pty: false, ...extras },
		undefined,
		undefined,
		ctx,
	) as Promise<{
		content: Array<{ text: string }>;
		details: { id: string; logPath: string; description?: string; retried?: boolean };
		isError?: boolean;
	}>;
}

/** babysit id named by a `babysit log -s ID` command. */
function babysitIdOf(logCommand: string): string {
	const match = / -s '([^']+)'/.exec(logCommand);
	if (!match) throw new Error(`no -s in ${logCommand}`);
	return match[1];
}

/** Environment for direct babysit calls: the default root, no inherited namespace. */
function babysitEnv(extra: Record<string, string> = {}): NodeJS.ProcessEnv {
	const env: NodeJS.ProcessEnv = { ...process.env, ...extra };
	delete env.BABYSIT_DIR;
	if (!("BABYSIT_NAMESPACE" in extra)) delete env.BABYSIT_NAMESPACE;
	return env;
}

const babysitSessionDir = (babysitId: string) => path.join(os.homedir(), ".babysit", "sessions", babysitId);
const metaFile = (id: string) => path.join(metadataRoot(), "meta", `${id}.json`);

/** Overwrite tracked metadata fields while keeping its babysit identity. */
function patchMeta(id: string, patch: Record<string, unknown>): void {
	writeFileSync(metaFile(id), JSON.stringify({ ...JSON.parse(readFileSync(metaFile(id), "utf8")), ...patch }));
}

test("babysit_run description schema rejects missing and blank labels", () => {
	const schema = tools.get("babysit_run").parameters;
	expect(schema.required).toContain("description");
	expect(schema.properties.description.type).toBe("string");
	expect(schema.properties.description.minLength).toBe(1);
	const pattern = new RegExp(schema.properties.description.pattern);
	for (const blank of ["", " ", "\t\n"]) expect(pattern.test(blank)).toBe(false);
	expect(pattern.test("Run tests")).toBe(true);
});

test("babysit_run rejects invalid descriptions before process or subagent side effects", async () => {
	const dir = mkdtempSync(path.join(os.tmpdir(), "babysit-description-"));
	try {
		for (const profile of [undefined, "subagent"]) {
			for (const description of [undefined, null, 42, {}, "", " \t\n "]) {
				const args: Record<string, unknown> = profile
					? { profile, task: "Do not start a model" }
					: { command: `touch '${path.join(dir, "spawned")}'` };
				if (description !== undefined) args.description = description;
				await expect(tools.get("babysit_run").execute("invalid-description", args, undefined, undefined, ctx)).rejects.toThrow(/description/i);
			}
		}
		expect(readdirSync(dir)).toEqual([]);
	} finally { rmSync(dir, { recursive: true, force: true }); }
});

test("babysit_run trims and persists local descriptions", async () => {
	const result = await run("printf description-ok", { description: "  Verify local persistence \n", foreground: true });
	expect(result.isError).not.toBe(true);
	expect(result.details.description).toBe("Verify local persistence");
	const meta = JSON.parse(readFileSync(metaFile(result.details.id), "utf8"));
	expect(meta.description).toBe("Verify local persistence");
});


test("completion descriptions survive single and batched messages", () => {
	const first = completionNotice("described", { description: "Verify build" });
	const single = buildProcessCompletionMessage([first]);
	expect(single.content).toContain("Verify build");
	expect(single.details.description).toBe("Verify build");
	const batch = buildProcessCompletionMessage([first, completionNotice("legacy")]);
	expect(batch.content).toContain("Verify build");
	expect(batch.details.processes[0].description).toBe("Verify build");
});

test("session previews prefer trimmed descriptions with legacy payload fallbacks", () => {
	expect(sessionPreview({ kind: "process", description: "  Run checks  ", command: "echo RAW" })).toBe("Run checks");
	expect(sessionPreview({ kind: "subagent", description: "Review changes", task: "RAW_TASK" })).toBe("Review changes");
	expect(sessionPreview({ kind: "process", command: "echo legacy" })).toBe("echo legacy");
	expect(sessionPreview({ kind: "subagent", task: "Legacy task" })).toBe("Legacy task");
	expect(sessionPreview({ kind: "process", description: " \t", command: "echo fallback" })).toBe("echo fallback");
	expect(sessionPreview(undefined)).toBe("");
});

const plainTheme = { fg: (_color: string, text: string) => text };
const stripSgr = (text: string) => text.replace(/\x1b\[[0-9;]*m/g, "");

test("session widget header counts running sessions by kind", () => {
expect(sessionWidgetSummary([{ kind: "subagent" }, { kind: "subagent" }, { kind: "process" }])).toBe("2 agents, 1 process running");
expect(sessionWidgetSummary([{ kind: "process" }, { kind: "process" }])).toBe("2 processes running");
expect(sessionWidgetSummary([{ kind: "subagent" }])).toBe("1 agent running");
});

test("session widget elapsed time changes once a minute", () => {
expect(sessionWidgetElapsed(-5)).toBe("<1m");
expect(sessionWidgetElapsed(59_999)).toBe("<1m");
expect(sessionWidgetElapsed(60_000)).toBe("1m");
expect(sessionWidgetElapsed(46 * 60_000 + 46_000)).toBe("46m");
expect(sessionWidgetElapsed(65 * 60_000)).toBe("1h 05m");
});

test("session widget rows put title left and id, host and elapsed time right", () => {
const now = 10 * 60_000;
const lines = sessionWidgetLines([
{ kind: "subagent", id: "dfg1b", title: "Snow cracks PR 1", startedAt: now - 46 * 60_000 },
{ kind: "process", id: "build", title: "  cargo\n build\x1b[31m ", host: "ts://yusuke-t4", startedAt: now },
{ kind: "process", id: "legacy", title: "" },
], 60, plainTheme, true, now);
expect(lines).toEqual([
"▾ 1 agent, 2 processes running",
"  @ Snow cracks PR 1".padEnd(60 - "dfg1b  46m".length) + "dfg1b  46m",
"  $ cargo build\\x1B[31m".padEnd(60 - "build  yusuke-t4  <1m".length) + "build  yusuke-t4  <1m",
"  $ ?".padEnd(60 - "legacy".length) + "legacy",
]);
for (const line of lines) expect(visibleWidth(line)).toBeLessThanOrEqual(60);
// Closed, only the header.
expect(sessionWidgetLines([{ kind: "process", id: "a", title: "A" }], 40, plainTheme, false, 0)).toEqual(["▸ 1 process running"]);
expect(sessionWidgetLines([], 40, plainTheme, true, 0)).toEqual([]);
});

test("session widget truncates titles before ids and counts rows past the limit", () => {
const narrow = sessionWidgetLines([{ kind: "subagent", id: "review", title: "日本語".repeat(20) }], 30, plainTheme, true, 0)[1];
expect(visibleWidth(narrow)).toBe(30);
expect(stripSgr(narrow)).toMatch(/^  @ 日本語.*… +review$/);
const many = Array.from({ length: SESSION_WIDGET_MAX_ROWS + 3 }, (_, i) => ({ kind: "process" as const, id: `p${i}`, title: `job ${i}` }));
const lines = sessionWidgetLines(many, 40, plainTheme, true, 0);
expect(lines.length).toBe(1 + SESSION_WIDGET_MAX_ROWS);
expect(lines.at(-1)).toBe(`  … ${many.length - (SESSION_WIDGET_MAX_ROWS - 1)} more`);
});

test("only the session id of a widget row is a link", () => {
expect(sessionLink("ts://yusuke-t4", "build-3f9a1c")).toBe("babysit://open?host=ts%3A%2F%2Fyusuke-t4&session=build-3f9a1c");
expect(sessionLink("user@server", "a b&c")).toBe("babysit://open?host=user%40server&session=a%20b%26c");
expect(sessionLink(LOCAL_HOST, "job")).toBe("babysit://open?host=local&session=job");
const link = sessionLink("ts://yusuke-t4", "review-1a2b3c");
const [, row] = sessionWidgetLines([{ kind: "subagent", id: "review", title: "Review", link }], 30, plainTheme, true, 0);
expect(row).toBe(`  @ Review${" ".repeat(30 - 10 - 6)}\x1b]8;;${link}\x1b\\review\x1b]8;;\x1b\\`);
expect(visibleWidth(row)).toBe(30);
});

test("a left press on the widget header toggles it once", () => {
const state = { open: true };
let renders = 0;
const widget = createSessionWidget(plainTheme, state, () => renders++, () => 0);
widget.update([{ kind: "process", id: "a", title: "A" }]);
const event = (type: string, y = 0) => ({ type, button: "left", x: 0, y, screenX: 0, screenY: 0, width: 40, height: 2, shift: false, alt: false, ctrl: false }) as any;
expect(widget.render(40).length).toBe(2);
expect(widget.handleMouse!(event("press"))).toEqual({ handled: true, render: true });
expect(widget.handleMouse!(event("release"))).toEqual({ handled: true, render: false });
expect(widget.handleMouse!(event("click"))).toEqual({ handled: true, render: false });
expect(state.open).toBe(false);
expect(renders).toBe(1);
expect(widget.render(40)).toEqual(["▸ 1 process running"]);
// Rows are plain text: a press there does nothing.
state.open = true;
expect(widget.handleMouse!(event("press", 1))).toBeUndefined();
expect(state.open).toBe(true);
});

test("tool call durations", () => {
expect(toolCallDuration(408)).toBe("408 ms");
expect(toolCallDuration(2_400)).toBe("2.4s");
expect(toolCallDuration(65_000)).toBe("1m 05s");
});

test("tool header puts name and summary left, linked ids and status right", () => {
const link = "babysit://open?host=local&session=dfg1b-123456";
const line = toolHeaderLine("babysit_send", "Assign PR 2", [{ text: "dfg1b", url: link }, { text: "pours" }], { text: "408 ms", color: "dim" }, 50, plainTheme);
expect(line).toBe(`babysit_send Assign PR 2${" ".repeat(50 - 24 - 21)}\x1b]8;;${link}\x1b\\dfg1b\x1b]8;;\x1b\\ · pours  408 ms`);
expect(visibleWidth(line)).toBe(50);
// The summary is cut before the ids and status are.
const cut = toolHeaderLine("babysit_wait", "Wait for the next worker to finish", [{ text: "dfg1b" }], { text: "running…", color: "muted" }, 40, plainTheme);
expect(stripSgr(cut).endsWith("…  dfg1b  running…")).toBe(true);
expect(visibleWidth(cut)).toBe(40);
expect(toolHeaderLine("babysit_check", "List", [], undefined, 40, plainTheme)).toBe("babysit_check List");
});

test("tool rows show links from results and only errors collapsed", () => {
const { renderCall, renderResult } = babysitToolRenderers("babysit_run");
const state: any = {};
let invalidated = 0;
const context = { state, isError: false, invalidate: () => invalidated++ };
const result = { content: [{ type: "text", text: "Process started (id: build)." }], details: { links: [{ text: "build", url: "babysit://x" }] } };
expect(renderResult(result, { expanded: false, isPartial: false }, plainTheme, context).render(80)).toEqual([]);
expect(invalidated).toBe(1);
// The same links do not invalidate again.
renderResult(result, { expanded: false, isPartial: false }, plainTheme, context);
expect(invalidated).toBe(1);
expect(renderResult(result, { expanded: true, isPartial: false }, plainTheme, context).render(80)).toEqual(["Process started (id: build)."]);
const header = renderCall({ description: "Build" }, plainTheme, { state, executionStarted: true, isPartial: false, isError: false, durationMs: 1200 }).render(40)[0];
expect(header.startsWith("babysit_run Build")).toBe(true);
expect(header.endsWith("build\x1b]8;;\x1b\\  1.2s")).toBe(true);
expect(renderCall({ description: "Build" }, plainTheme, { state: {}, executionStarted: true, isPartial: true, isError: false }).render(30)[0])
.toBe(`babysit_run Build${" ".repeat(30 - 17 - 8)}running…`);
const failed = { content: [{ type: "text", text: "a\nb\nc\nd\ne" }] };
expect(renderResult(failed, { expanded: false, isPartial: false }, plainTheme, { state: {}, isError: true, invalidate() {} }).render(80))
.toEqual(["a", "b", "c", "… 2 more lines"]);
});

test("subagent reuse hint reflects caller-specified idle grace", () => {
	expect(subagentReuseHint("5m")).toContain("5m idle grace");
	for (const disabled of ["none", "off", "0"]) {
		expect(subagentReuseHint(disabled)).toBe("Session remains available until its absolute timeout.");
	}
});

test("the widget orders only active sessions oldest first, including idle workers", () => {
	const sessions = [
		{ id: "success", state: "exited", exit_code: 0 },
		{ id: "running", state: "running" },
		{ id: "dead", state: "dead" },
		{ id: "idle", state: "running" },
		{ id: "failed", state: "exited", exit_code: 1 },
		{ id: "killed", state: "killed" },
	];
	expect(activeSessions(sessions, (id) => id === "idle" ? 20 : 10).map((session) => session.id)).toEqual(["running", "idle"]);
	expect(sessions[0].id).toBe("success");
});

test("old agent launch argv is readable without shell quoting", () => {
	expect(readableLaunchCommand("'node' '--' 'pi' '--append-system-prompt' 'worker pi'\\''s RPC protocol'"))
		.toBe("node -- pi --append-system-prompt worker pi's RPC protocol");
	expect(readableLaunchCommand("node -- pi --mode rpc")).toBe("node -- pi --mode rpc");
});




test("babysit version policy requires 0.16.0 or newer", () => {
	expect(isSupportedBabysitVersion("babysit 0.15.2")).toBe(false);
	expect(isSupportedBabysitVersion("babysit 0.16.0-beta.1")).toBe(false);
	expect(isSupportedBabysitVersion("babysit 0.16.0")).toBe(true);
	expect(isSupportedBabysitVersion("babysit 0.17.0-beta.1")).toBe(true);
	expect(isSupportedBabysitVersion("babysit 1.0.0")).toBe(true);
	expect(isSupportedBabysitVersion("unknown")).toBe(false);
});

test("a missing babysit executable returns the actionable install hint", () => {
	const hint = babysitSpawnInstallHint(
		Object.assign(new Error("spawn ENOENT"), { code: "ENOENT" }),
	);
	expect(hint).toContain("binary was not found");
	expect(hint).toContain("cargo install");
	expect(
		babysitSpawnInstallHint(Object.assign(new Error("denied"), { code: "EPERM" })),
	).toBeNull();
});

test("process commands receive current Pi session metadata", () => {
	expect(processSessionEnvironment(ctx as any)).toEqual({
		PI_SESSION_ID: "test-session-id",
		PI_SESSION_FILE: "/tmp/test-session.jsonl",
		PI_PROVIDER: "test-provider",
		PI_MODEL: "test-model",
		PI_REASONING_LEVEL: "high",
	});
	const ephemeral = processSessionEnvironment({
		...ctx,
		sessionManager: { ...ctx.sessionManager, getSessionFile: () => undefined },
		model: undefined,
	} as any);
	expect(ephemeral.PI_SESSION_FILE).toBeUndefined();
	expect(ephemeral.PI_PROVIDER).toBeUndefined();
	expect(ephemeral.PI_MODEL).toBeUndefined();
});

test("RPC response offsets exclude lifecycle events from the preceding run", () => {
	const previousEnd = `${JSON.stringify({ type: "agent_end", messages: [] })}\r\n`;
	const other = `${JSON.stringify({ id: "app-1", type: "response", command: "prompt", success: true })}\r\n`;
	const response = `${JSON.stringify({ id: "rpc-1", type: "response", command: "prompt", success: true })}\r\n`;
	const nextRun = `${JSON.stringify({ type: "agent_start" })}\r\n`;
	const bytes = Buffer.from(previousEnd + other + response + nextRun);
	const since = 100;
	const parsed = parseRpcResponseBytes(bytes, since, "prompt", "rpc-1");

	// Another client's response to the same command is not ours.
	expect(parsed.ok).toBe(true);
	if (!parsed.ok) throw new Error(parsed.error);
	expect(parsed.offset).toBe(since + Buffer.byteLength(previousEnd + other + response));
	expect(parseEvents(nextRun)).toMatchObject({ agentStarts: 1, agentEnds: 0 });
});

test("RPC response waits for a complete top-level response record", () => {
	const pattern = new RegExp(rpcResponsePattern("rpc-123").replace(/^\(\?m\)/, ""), "m");
	const assistantText = `${JSON.stringify({
		type: "message_end",
		message: { role: "assistant", content: [{ type: "text", text: '\\"command\\":\\"steer\\"' }] },
	})}\n`;
	const nestedResponse = `${JSON.stringify({
		type: "event",
		details: { type: "response", command: "steer", success: true },
	})}\n`;
	const partial = JSON.stringify({ id: "rpc-123", type: "response", command: "steer", success: true });
	const complete = `${partial}\n`;
	const idLast = `${JSON.stringify({ type: "response", command: "steer", success: true, id: "rpc-123" })}\n`;
	const withoutId = `${JSON.stringify({ type: "response", command: "steer", success: true })}\n`;
	const otherId = `${JSON.stringify({ id: "rpc-1234", type: "response", command: "steer", success: true })}\n`;
	const command = `${JSON.stringify({ id: "rpc-123", type: "steer", message: "x" })}\n`;

	expect(pattern.test(assistantText)).toBe(false);
	expect(pattern.test(nestedResponse)).toBe(false);
	expect(pattern.test(partial)).toBe(false);
	expect(pattern.test(complete)).toBe(true);
	expect(pattern.test(idLast)).toBe(true);
	// Only the answer to this command: not someone else's, nor the command itself.
	expect(pattern.test(withoutId)).toBe(false);
	expect(pattern.test(otherId)).toBe(false);
	expect(pattern.test(command)).toBe(false);
});

test("terminal subagent progress cache entries are pruned while running entries remain", () => {
	const cache = new Map([
		["working", { progress: 1 }],
		["done", { progress: 2 }],
		["missing", { progress: 3 }],
	]);
	const removed = pruneTerminalSessionCache(cache, [
		{ id: "working", state: "running" },
		{ id: "done", state: "exited" },
	]);

	expect(removed).toBe(2);
	expect([...cache.keys()]).toEqual(["working"]);
});

test("parseEvents derives the final state from an RPC log", () => {
	const assistant = {
		role: "assistant",
		content: [{ type: "text", text: "final answer" }],
		usage: { totalTokens: 1234, cost: { total: 0.25 } },
	};
	const events = [
		{ type: "agent_start" },
		{ type: "turn_start" },
		{ type: "message_start", message: { role: "assistant", content: [] } },
		{
			type: "message_update",
			message: { role: "assistant", content: [{ type: "text", text: "final " }] },
			assistantMessageEvent: { type: "text_delta", delta: "final ", partial: { text: "final " } },
		},
		{
			type: "message_update",
			message: assistant,
			assistantMessageEvent: { type: "text_delta", delta: "answer", partial: assistant },
		},
		{ type: "tool_execution_start", toolName: "read", args: { path: "README.md" } },
		{ type: "tool_execution_end", toolName: "read", isError: false, result: { content: [] } },
		{ type: "message_end", message: assistant },
		{ type: "agent_end", messages: [assistant] },
		{ type: "agent_settled" },
	];
	const raw = events.map((event) => JSON.stringify(event)).join("\n");
	expect(parseEvents(raw)).toMatchObject({
		done: true,
		finalText: "final answer",
		turns: 1,
		tokens: 1234,
		cost: 0.25,
	});
});

test("subagent progress accumulates usage and captures extension errors", () => {
	const events = [
		{
			type: "message_end",
			message: {
				role: "assistant",
				content: [{ type: "text", text: "first" }],
				usage: {
					input: 100,
					output: 20,
					cacheRead: 300,
					cacheWrite: 4,
					reasoning: 5,
					totalTokens: 420,
					cost: { input: 0.03, output: 0.06, cacheRead: 0.02, cacheWrite: 0.01, total: 0.12 },
				},
			},
		},
		{
			type: "message_end",
			message: {
				role: "assistant",
				content: [{ type: "text", text: "final" }],
				usage: {
					input: 50,
					output: 10,
					cacheRead: 400,
					totalTokens: 460,
					cost: { input: 0.02, output: 0.04, cacheRead: 0.02, total: 0.08 },
				},
			},
		},
		{
			type: "extension_error",
			extensionPath: "/tmp/broken-extension.ts",
			error: "stale context",
		},
	];
	const progress = parseEvents(events.map((event) => JSON.stringify(event)).join("\n"));
	expect(progress).toMatchObject({
		finalText: "final",
		tokens: 460,
		modelCalls: 2,
		usageTokens: 880,
		inputTokens: 150,
		outputTokens: 30,
		cacheReadTokens: 700,
		cacheWriteTokens: 4,
		reasoningTokens: 5,
		cost: 0.2,
		inputCost: 0.05,
		outputCost: 0.1,
		cacheReadCost: 0.04,
		cacheWriteCost: 0.01,
		errorMsg: "/tmp/broken-extension.ts: stale context",
	});
});

test("the usage roll-up charges an agent's session totals taken at a settle, or at its end", () => {
	const stats = (input: number, cost: number) => ({
		type: "response",
		id: "pi-babysit-status",
		command: "get_session_stats",
		success: true,
		data: { tokens: { input, output: 10, cacheRead: 100, cacheWrite: 5, total: input + 115 }, cost, contextUsage: { tokens: 1 } },
	});
	const state = {
		type: "response",
		id: "pi-babysit-status",
		command: "get_state",
		success: true,
		data: { model: { provider: "anthropic", id: "claude-opus-5-5" } },
	};
	const lines = (events: unknown[]) => events.map((event) => JSON.stringify(event)).join("\n");
	// Taken while the agent works: due only once the agent has ended.
	const working = parseEvents(lines([{ type: "agent_start" }, stats(50, 0.5), state]));
	expect(working.sessionStats).toEqual({ totals: { input: 50, output: 10, cacheRead: 100, cacheWrite: 5, cost: 0.5 }, idle: false });
	expect(working.sessionModel).toEqual({ provider: "anthropic", id: "claude-opus-5-5" });
	expect(usageChargeDue(working, false, undefined)).toBeUndefined();
	expect(usageChargeDue(working, true, undefined)?.usage).toEqual({
		input: 50,
		output: 10,
		cacheRead: 100,
		cacheWrite: 5,
		totalTokens: 165,
		cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0.5 },
	});
	// Taken after a settle, also after the task settled (a later message from
	// anyone): the increase since the last charge is due.
	const settled = parseEvents(lines([
		{ type: "agent_start" },
		{ type: "agent_end", messages: [] },
		{ type: "agent_settled" },
		stats(50, 0.5),
		{ type: "agent_start" },
		stats(70, 0.7),
		{ type: "agent_end", messages: [] },
		{ type: "agent_settled" },
		stats(90, 0.9),
	]));
	expect(settled.taskSettled).toBe(true);
	const due = usageChargeDue(settled, false, { input: 50, output: 10, cacheRead: 100, cacheWrite: 5, cost: 0.5 });
	expect(due?.totals).toEqual({ input: 90, output: 10, cacheRead: 100, cacheWrite: 5, cost: 0.9 });
	expect(due?.usage.input).toBe(40);
	expect(due?.usage.totalTokens).toBe(40);
	expect(due?.usage.cost.total).toBeCloseTo(0.4);
	// Nothing new, a failed or malformed answer: nothing is charged.
	expect(usageChargeDue(settled, true, { input: 90, output: 10, cacheRead: 100, cacheWrite: 5, cost: 0.9 })).toBeUndefined();
	expect(parseEvents(lines([{ ...stats(1, 1), success: false }])).sessionStats).toBeUndefined();
	expect(sessionTotalsOf({ tokens: { input: 1, output: 1, cacheRead: 1 }, cost: 1 })).toBeUndefined();
	// A total that went down (a replaced session) is no increase, never negative.
	expect(usageIncrease(
		{ input: 5, output: 0, cacheRead: 0, cacheWrite: 0, cost: 0.1 },
		{ input: 9, output: 0, cacheRead: 0, cacheWrite: 0, cost: 0.05 },
	)?.input).toBe(0);
});

test("subagent progress bounds rendered tool history while preserving the exact count", () => {
	const progress = parseEvents(
		Array.from({ length: 250 }, (_, index) => ({
			type: "tool_execution_start",
			toolName: "read",
			args: { path: `file-${index}` },
		}))
			.map((event) => JSON.stringify(event))
			.join("\n"),
	);
	expect(progress.toolCallCount).toBe(250);
	expect(progress.toolCalls).toHaveLength(200);
	expect(progress.toolCalls[0]?.summary).toContain("file-50");
});

test("subagent budgets report the first reached limit", () => {
	const progress = parseEvents(
		[
			{ type: "turn_start" },
			{ type: "tool_execution_start", toolName: "read", args: { path: "a" } },
			{
				type: "message_end",
				message: {
					role: "assistant",
					content: [],
					usage: { totalTokens: 500, cost: { total: 0.25 } },
				},
			},
		]
			.map((event) => JSON.stringify(event))
			.join("\n"),
	);
	expect(subagentBudgetViolation(progress, { maxCost: 0.2 })).toContain("maxCost");
	expect(subagentBudgetViolation(progress, { maxTurns: 1 })).toContain("maxTurns");
	expect(subagentBudgetViolation(progress, { maxToolCalls: 1 })).toContain("maxToolCalls");
	expect(subagentBudgetViolation(progress, { maxUsageTokens: 500 })).toContain("maxUsageTokens");
	expect(subagentBudgetViolation(progress, { maxCost: 1 })).toBeNull();
	expect(subagentBudgetSoftViolation(progress, { maxCost: 0.3 })).toContain("80%");
	expect(subagentBudgetSoftViolation(progress, { maxTurns: 2 })).toBeNull();
});

test("subagents see their absolute timeout and are warned once most of it has elapsed", () => {
	const start = Date.parse("2026-12-09T16:00:00Z");
	const timeoutMs = 15 * 60_000;
	const deadline = start + timeoutMs;

	expect(subagentDeadline({ deadlineAt: deadline, startedAt: start + 5_000, timeoutMs })).toBe(deadline);
	expect(subagentDeadline({ startedAt: start, timeoutMs })).toBe(deadline);
	expect(subagentDeadline({ startedAt: start })).toBeUndefined();

	const note = subagentTimeNote(deadline, timeoutMs, start + 60_000);
	expect(note).toContain("stopped at 2026-12-09T16:15:00Z");
	expect(note).toContain("15m00s timeout");
	expect(note).toContain("about 14m00s remain");
	expect(note).toContain("date -u");
	expect(subagentTimeNote(undefined, undefined, start)).toBeNull();

	// 80% of 15m: the warning window opens 3m before the deadline.
	expect(subagentTimeWarningDue(deadline, timeoutMs, deadline - 180_001)).toBe(false);
	expect(subagentTimeWarningDue(deadline, timeoutMs, deadline - 180_000)).toBe(true);
	expect(subagentTimeWarningDue(deadline, timeoutMs, deadline)).toBe(false);
	expect(subagentTimeWarningDue(undefined, undefined, deadline - 1)).toBe(false);
	expect(subagentTimeWarning(deadline, deadline - 150_000)).toContain("about 2m30s remain");
});

test("babysit_wait returns an answer without nested usage: the poller rolls usage up", async () => {
	const events = [
		{ type: "agent_start" },
		{ type: "turn_start" },
		{
			type: "message_end",
			message: {
				role: "assistant",
				content: [{ type: "text", text: "accounted answer" }],
				usage: {
					input: 100,
					output: 20,
					cacheRead: 300,
					cacheWrite: 4,
					totalTokens: 424,
					cost: { input: 0.1, output: 0.2, cacheRead: 0.03, cacheWrite: 0.01, total: 0.34 },
				},
			},
		},
		{ type: "agent_end", messages: [] },
		{ type: "agent_settled" },
	].map((event) => JSON.stringify(event)).join("\n") + "\n";
	const encoded = Buffer.from(events).toString("base64");
	const processResult = await run(`printf %s '${encoded}' | base64 -d`);
	patchMeta(processResult.details.id, { kind: "subagent", task: "accounting test", promptOffset: 0 });

	const [first, second] = await Promise.all([
		tools.get("babysit_wait").execute("usage-first", { description: "Verify wait behavior", id: processResult.details.id }),
		tools.get("babysit_wait").execute("usage-second", { description: "Verify wait behavior", id: processResult.details.id }),
	]);
	// Usage is charged by the poller's roll-up (pi.appendUsage), never on a
	// tool result, so nothing is counted twice.
	for (const result of [first, second]) {
		expect(result.usage).toBeUndefined();
		expect(result.content[0].text).toContain("accounted answer");
	}
});

test("multi-wait output defaults to an 8 KB context cap", () => {
	const clipped = clipMultiWaitResult("界".repeat(10_000));
	expect(Buffer.byteLength(clipped, "utf8")).toBeLessThanOrEqual(8_000);
	expect(clipped).toContain("bytes elided");
	expect(Buffer.byteLength(clipMultiWaitResult("x".repeat(30_000), 24_000), "utf8")).toBeLessThanOrEqual(24_000);
});

test("completed subagents surface extension errors alongside final text", () => {
	const progress = parseEvents(
		[
			{
				type: "message_end",
				message: { role: "assistant", content: [{ type: "text", text: "useful final" }] },
			},
			{ type: "extension_error", extensionPath: "broken.ts", error: "hook failed" },
		]
			.map((event) => JSON.stringify(event))
			.join("\n"),
	);
	const completed = buildSubagentDoneResult(progress);
	expect(completed.ok).toBe(false);
	expect(completed.body).toContain("broken.ts: hook failed");
	expect(completed.body).toContain("useful final");
});

test("subagent progress captures provider failures reported after prompt acceptance", () => {
	const progress = parseEvents(
		JSON.stringify({
			type: "message_end",
			message: {
				role: "assistant",
				content: [],
				stopReason: "error",
				errorMessage: "No API key found for provider",
			},
		}),
	);
	expect(progress.errorMsg).toContain("No API key");
	expect(progress.modelCalls).toBe(0);
});

test("subagent exit diagnostics never include raw RPC tails", () => {
	const progress = parseEvents(
		JSON.stringify({
			type: "extension_error",
			extensionPath: "broken.ts",
			error: "provider hook failed",
		}),
	);
	const diagnostic = buildSubagentExitDiagnostic(progress, "/tmp/subagent/output.log");
	expect(diagnostic).toContain("broken.ts: provider hook failed");
	expect(diagnostic).toContain("Full log: /tmp/subagent/output.log");
	expect(diagnostic).not.toContain('"type":"message_update"');
});

test("killed subagents preserve their partially streamed final answer", () => {
	const progress = parseEvents(
		[
			{
				type: "message_end",
				message: { role: "assistant", content: [{ type: "text", text: "Earlier status note" }] },
			},
			{ type: "turn_start" },
			{ type: "message_update", assistantMessageEvent: { type: "text_delta", delta: "## Findings\n" } },
			{ type: "message_update", assistantMessageEvent: { type: "text_delta", delta: "Useful partial review" } },
		]
			.map((event) => JSON.stringify(event))
			.join("\n"),
	);
	const diagnostic = buildSubagentExitDiagnostic(progress, "/tmp/subagent/output.log");
	expect(diagnostic).toContain("## Findings\nUseful partial review");
	expect(diagnostic).not.toContain("Earlier status note");
	expect(diagnostic).not.toContain("no structured error");
});

test("self-reaper parked detection cannot be spoofed by command output", () => {
	expect(
		selfReaperIsParked([
			{
				role: "toolResult",
				toolName: "babysit_run",
				content: "Process started (id: build). [notify-on-exit]\nLog: /tmp/output.log",
				details: { id: "build", kind: "process", status: "started" },
			},
		]),
	).toBe(true);
	expect(
		selfReaperIsParked([
			{ role: "toolResult", toolName: "babysit_run", content: "command printed [notify-on-exit]" },
		]),
	).toBe(false);
});

test("a process explicitly collected in the same subagent run is not left parked", () => {
	const messages = [
		{
			role: "toolResult",
			toolName: "babysit_run",
			content: "Process started (id: build). [notify-on-exit]\nLog: /tmp/output.log",
			details: { id: "build", kind: "process", status: "started" },
		},
		{
			role: "toolResult",
			toolName: "babysit_wait",
			content: "Process build completed successfully.",
			details: { status: { id: "build", state: "exited", exit_code: 0 } },
		},
		{ role: "assistant", content: [{ type: "text", text: "finished" }] },
	];
	expect(selfReaperIsParked(messages)).toBe(false);
	const log = [{ type: "agent_start" }, { type: "agent_end", messages }, { type: "agent_settled" }]
		.map((event) => JSON.stringify(event))
		.join("\n");
	expect(parseEvents(log)).toMatchObject({ done: true, waitingOnProcess: false });
});

test("parked reconciliation is ordered and consumes matching process ids once", () => {
	const start = (id: string) => ({
		role: "toolResult",
		toolName: "babysit_run",
		content: `Process started (id: ${id}). [notify-on-exit]\nLog: /tmp/${id}.log`,
		details: { id, kind: "process", status: "started" },
	});
	const wait = (id: string, state = "exited") => ({
		role: "toolResult",
		toolName: "babysit_wait",
		content: "wait result",
		details: { status: { id, state } },
	});

	expect(selfReaperIsParked([wait("build"), start("build")])).toBe(true);
	expect(selfReaperIsParked([start("build"), start("build"), wait("build")])).toBe(true);
	expect(
		selfReaperIsParked([start("a"), start("b"), {
			role: "toolResult",
			toolName: "babysit_wait",
			content: "all finished",
			details: { results: [{ id: "a", kind: "exited" }, { id: "b", kind: "exited" }] },
		}]),
	).toBe(false);
	expect(selfReaperIsParked([start("build"), wait("build", "running")])).toBe(true);
	expect(selfReaperIsParked([start("build"), {
		role: "toolResult",
		toolName: "babysit_wait",
		content: "malformed",
		details: { status: { id: "build" } },
	}])).toBe(true);
	expect(selfReaperIsParked([start("build"), {
		role: "toolResult",
		toolName: "babysit_kill",
		content: "killed",
		details: { id: "build", status: "killed" },
	}])).toBe(false);
	expect(selfReaperIsParked([start("build"), {
		role: "toolResult",
		toolName: "babysit_wait",
		content: "first finished",
		details: { first: { id: "build", kind: "exited" }, remaining: ["other"] },
	}])).toBe(false);
});

test("self-reaper exits an already-idle RPC worker when its grace elapses", () => {
	const script = `
		process.env.PI_BABYSIT_REAP_AFTER = "10ms";
		const { default: installReaper } = await import("./self-reap.ts");
		const handlers = new Map();
		installReaper({ on: (name, handler) => handlers.set(name, handler) });
		handlers.get("agent_end")({ messages: [] });
		handlers.get("agent_settled")();
		setTimeout(() => process.exit(42), 200);
	`;
	const child = spawnSync("bun", ["--eval", script], {
		cwd: path.dirname(import.meta.path),
		encoding: "utf8",
	});
	expect(child.status, child.stderr).toBe(0);
});

test("self-reaper pauses while compacting and reaps an agent still idle after it", () => {
	const script = `
		process.env.PI_BABYSIT_REAP_AFTER = "50ms";
		const { default: installReaper } = await import("./self-reap.ts");
		const handlers = new Map();
		installReaper({ on: (name, handler) => handlers.set(name, handler) });
		let over = false;
		const exit = process.exit.bind(process);
		process.exit = (code) => exit(over ? code : 43);
		// compact_context: the run is aborted, then the session compacts.
		handlers.get("agent_end")({ messages: [] });
		handlers.get("agent_settled")({ aborted: true });
		handlers.get("session_before_compact")({});
		setTimeout(() => {
			over = true;
			handlers.get("session_compact")({});
		}, 200);
		setTimeout(() => process.exit(42), 600);
	`;
	const child = spawnSync("bun", ["--eval", script], {
		cwd: path.dirname(import.meta.path),
		encoding: "utf8",
	});
	expect(child.status, child.stderr).toBe(0);
});

test("an aborted run interrupts the task; the first settle that is not aborted ends it", () => {
	const log = (events: unknown[]) => events.map((event) => JSON.stringify(event)).join("\n");
	const first = [
		{ type: "agent_start" },
		{ type: "message_end", message: { role: "user", content: [{ type: "text", text: "Message from agent \"lead\" (host h, session s):\n\ntask" }] } },
		{ type: "message_end", message: { role: "assistant", content: [{ type: "text", text: "Let me pull the files." }] } },
		{ type: "agent_end", messages: [] },
		{ type: "agent_settled", aborted: true },
	];
	const interrupted = parseEvents(log(first));
	expect(interrupted).toMatchObject({ done: false, taskSettled: false, interrupted: true, interruptions: 1, running: false, resumedBy: [] });
	expect(unfinishedTaskState(interrupted)).toStartWith("interrupted:");

	// A compaction after the abort (compact_context).
	const compacting = parseEvents(log([...first, { type: "compaction_start", reason: "manual" }]));
	expect(compacting).toMatchObject({ done: false, interrupted: true, compacting: true });
	expect(unfinishedTaskState(compacting)).toStartWith("compacting after an interruption");

	// Someone else's prompt resumes the task: it is the same task.
	const resumed = [
		...first,
		{ type: "response", command: "prompt", success: true, data: { disposition: "started" } },
		{ type: "agent_start" },
		{ type: "message_end", message: { role: "user", content: [{ type: "text", text: "what is the status?\nsecond line" }] } },
	];
	const working = parseEvents(log(resumed));
	expect(working).toMatchObject({ done: false, running: true, interrupted: false, interruptions: 1, resumedBy: ["what is the status?"] });
	expect(unfinishedTaskState(working)).toBe("working after 1 interruption");

	const done = parseEvents(log([
		...resumed,
		{ type: "message_end", message: { role: "assistant", content: [{ type: "text", text: "status answer" }] } },
		{ type: "agent_end", messages: [] },
		{ type: "agent_settled", aborted: false },
		// Later runs belong to later messages.
		{ type: "agent_start" },
		{ type: "agent_end", messages: [] },
		{ type: "agent_settled", aborted: true },
	]));
	expect(done).toMatchObject({ done: true, taskSettled: true, interruptions: 1, finalText: "status answer" });
	expect(interruptionNote(done)).toBe("after 1 interruption; resumed by: \"what is the status?\"");
	expect(done.firstMessageLine).toStartWith("Message from agent");

	// A run resumed by a custom message (a process-exit notification) is named by its type.
	const byCustom = parseEvents(log([
		...first,
		{ type: "agent_start" },
		{ type: "message_end", message: { role: "custom", customType: "pi-babysit-process-end", content: "exited" } },
		{ type: "agent_end", messages: [] },
		{ type: "agent_settled", aborted: true },
		{ type: "agent_start" },
		{ type: "agent_end", messages: [] },
		{ type: "agent_settled" },
	]));
	expect(byCustom).toMatchObject({ done: true, interruptions: 2 });
	expect(interruptionNote(byCustom)).toBe("after 2 interruptions; resumed by: \"(pi-babysit-process-end message)\"");
	expect(interruptionNote(parseEvents(log([{ type: "agent_start" }, { type: "agent_end", messages: [] }, { type: "agent_settled" }])))).toBeUndefined();
});

test("RPC logs track parked, resumed, and failed RPC state", () => {
	const parkedEnd = {
		type: "agent_end",
		messages: [
			{
				role: "toolResult",
				toolName: "babysit_run",
				content: [
					{
						type: "text",
						text: "Process started (id: build). [notify-on-exit]\nLog: /tmp/output.log",
					},
				],
				details: { kind: "process", status: "started" },
			},
		],
	};
	const parkedEvents = [
		{ type: "agent_start" },
		{
			type: "message_update",
			message: { role: "assistant", content: [{ type: "text", text: "waiting" }] },
			assistantMessageEvent: { type: "text_delta", delta: "waiting", partial: { text: "waiting" } },
		},
		parkedEnd,
		{ type: "agent_settled" },
	];
	const compare = (events: unknown[]) => parseEvents(events.map((event) => JSON.stringify(event)).join("\n"));

	expect(compare(parkedEvents)).toMatchObject({ done: false, waitingOnProcess: true });
	expect(
		compare([
			...parkedEvents,
			{ type: "agent_start" },
			{ type: "message_end", message: { role: "assistant", content: [{ type: "text", text: "finished" }] } },
			{ type: "agent_end", messages: [{ role: "assistant" }] },
			{ type: "agent_settled" },
		]),
	).toMatchObject({ done: true, waitingOnProcess: false, finalText: "finished", agentStarts: 2, agentEnds: 2 });
	// A failed command is reported to whoever sent it, never as the task's error:
	// another client (babysit-app, another pi) may have sent it.
	expect(compare([{ id: "app-1", type: "response", command: "prompt", success: false, error: "rejected" }]).errorMsg).toBeUndefined();

	// agent_end is only a low-level run boundary; retries and continuations may follow.
	expect(compare([{ type: "agent_start" }, { type: "agent_end", messages: [] }])).toMatchObject({
		done: false,
		agentSettled: 0,
	});

	// A model note after the process-start result must not defeat parked detection.
	expect(
		compare([
			{ type: "agent_start" },
			{
				type: "agent_end",
				messages: [
					...parkedEnd.messages,
					{ role: "assistant", content: [{ type: "text", text: "Started; awaiting completion." }] },
				],
			},
			{ type: "agent_settled" },
		]),
	).toMatchObject({ done: false, waitingOnProcess: true });
});



test("agent guidance describes an independent agent and reflects shell availability", () => {
	const guidance = agentGuidance();
	expect(guidance).toContain("independent pi agent session");
	expect(guidance).toContain("sender line");
	expect(guidance).toContain("final answer");
	expect(guidance).toContain("babysit-app; their instructions take precedence");
	expect(guidance).toContain("start agents of your own");
	expect(guidance).toContain("Never start an interactive (TUI) pi");
	expect(guidance).toContain("Direct bash is unavailable");
	expect(guidance).not.toContain("cannot start");

	const noShell = agentGuidance(false);
	expect(noShell).toContain("No shell execution tool is available");
});

test("new subagent tasks require a confirmed settled worker", () => {
	expect(resolveSubagentSendMode("auto", true, false)).toEqual({ mode: "steer" });
	expect(resolveSubagentSendMode("auto", undefined, undefined)).toEqual({ mode: "steer" });
	expect(resolveSubagentSendMode("auto", false, false)).toEqual({ mode: "steer" });
	expect(resolveSubagentSendMode("auto", false, true)).toEqual({ mode: "task" });
	expect(resolveSubagentSendMode("steer", undefined, undefined)).toEqual({ mode: "steer" });
	expect(resolveSubagentSendMode("task", true, false)).toEqual({ error: "busy" });
	expect(resolveSubagentSendMode("task", undefined, undefined)).toEqual({ error: "unknown" });
	expect(resolveSubagentSendMode("task", false, false)).toEqual({ error: "unsettled" });
	expect(resolveSubagentSendMode("task", false, true)).toEqual({ mode: "task" });
	// An interrupted task (an aborted run, the agent idle): auto resumes it with a
	// prompt (steering would only queue); a new task is refused. While it streams
	// again, auto steers.
	expect(resolveSubagentSendMode("auto", false, false, false, true)).toEqual({ mode: "resume" });
	expect(resolveSubagentSendMode("task", false, false, false, true)).toEqual({ error: "interrupted" });
	expect(resolveSubagentSendMode("steer", false, false, false, true)).toEqual({ mode: "steer" });
	expect(resolveSubagentSendMode("auto", true, false, false, true)).toEqual({ mode: "steer" });
	expect(resolveSubagentSendMode("auto", false, false, true, true)).toEqual({ mode: "task" });
	// An agent this pi does not own: idle means a prompt, streaming means steering,
	// whatever its task state (it is not ours to protect).
	expect(resolveSubagentSendMode("auto", false, false, true)).toEqual({ mode: "task" });
	expect(resolveSubagentSendMode("auto", false, undefined, true)).toEqual({ mode: "task" });
	expect(resolveSubagentSendMode("auto", true, true, true)).toEqual({ mode: "steer" });
	expect(resolveSubagentSendMode("auto", undefined, undefined, true)).toEqual({ mode: "steer" });
	expect(resolveSubagentSendMode("task", false, false, true)).toEqual({ mode: "task" });
	expect(resolveSubagentSendMode("task", true, true, true)).toEqual({ error: "busy" });
	expect(resolveSubagentSendMode("task", undefined, undefined, true)).toEqual({ error: "unknown" });
});

test("exclusive claim files elect exactly one caller across processes", async () => {
	const dir = mkdtempSync(path.join(os.tmpdir(), "pi-babysit-claim-"));
	const marker = path.join(dir, "usage.claimed");
	try {
		const modulePath = path.join(process.cwd(), "index.ts");
		const script =
			`import { claimFileOnce } from ${JSON.stringify(modulePath)};` +
			`process.exit(claimFileOnce(${JSON.stringify(marker)}, String(process.pid)) ? 0 : 1);`;
		const children = Array.from({ length: 8 }, () =>
			Bun.spawn([process.execPath, "-e", script], { stdout: "ignore", stderr: "pipe" }),
		);
		const statuses = await Promise.all(children.map((child) => child.exited));
		expect(statuses.filter((status) => status === 0)).toHaveLength(1);
		expect(claimFileOnce(marker, "late")).toBe(false);
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
});

test("process lifecycle defaults follow ownership and explicit overrides win", () => {
	expect(resolveProcessLifecycle(undefined, true)).toBe("attached");
	expect(resolveProcessLifecycle(undefined, false)).toBe("detached");
	expect(resolveProcessLifecycle("detached", true)).toBe("detached");
	expect(resolveProcessLifecycle("attached", false)).toBe("attached");
});

test("mode-specific notification and budget parameters reject misuse", async () => {
	const processBudget = await tools.get("babysit_run").execute(
		"process-budget",
		{ description: "Check budget validation", command: "true", maxCost: 1 },
		undefined,
		undefined,
		ctx,
	);
	expect(processBudget.isError).toBe(true);
	expect(processBudget.content[0]?.text).toContain("require profile 'subagent'");

	const subagentGroup = await tools.get("babysit_run").execute(
		"subagent-group",
		{ description: "Check notification validation", profile: "subagent", task: "do nothing", notificationGroup: "checks" },
		undefined,
		undefined,
		ctx,
	);
	expect(subagentGroup.isError).toBe(true);
	expect(subagentGroup.content[0]?.text).toContain("process mode");

	const subagentLifecycle = await tools.get("babysit_run").execute(
		"subagent-lifecycle",
		{ description: "Check lifecycle validation", profile: "subagent", task: "do nothing", lifecycle: "attached" },
		undefined,
		undefined,
		ctx,
	);
	expect(subagentLifecycle.isError).toBe(true);
	expect(subagentLifecycle.content[0]?.text).toContain("process mode");

	const backgroundAttached = await tools.get("babysit_run").execute(
		"background-attached",
		{ description: "Check attached background validation", command: "sleep 1", lifecycle: "attached" },
		undefined,
		undefined,
		interactiveCtx,
	);
	expect(backgroundAttached.isError).toBe(true);
	expect(backgroundAttached.content[0]?.text).toContain("requires `foreground: true`");

	const subagentContinueAfter = prepareBabysitRunArguments({
		profile: "subagent",
		task: "do nothing",
		continueAfterStart: true,
	});
	expect(subagentContinueAfter).toEqual({ profile: "subagent", task: "do nothing" });
	expect(
		prepareBabysitRunArguments({
			profile: "subagent",
			task: "do nothing",
			foreground: true,
			continueAfterStart: true,
		}),
	).toEqual({
		profile: "subagent",
		task: "do nothing",
		foreground: true,
		continueAfterStart: true,
	});

	const conflictingProcessModes = await tools.get("babysit_run").execute(
		"foreground-continue",
		{ description: "Check conflicting modes", command: "true", foreground: true, continueAfterStart: true },
		undefined,
		undefined,
		ctx,
	);
	expect(conflictingProcessModes.isError).toBe(true);
	expect(conflictingProcessModes.content[0]?.text).toContain("mutually exclusive");
});

test("multi-wait rejects duplicates and excessive fan-out before spawning waits", async () => {
	const duplicate = await tools.get("babysit_wait").execute(
		"duplicate-wait",
		{ description: "Verify wait behavior", ids: ["same", "same"] },
		undefined,
		undefined,
		ctx,
	);
	expect(duplicate.isError).toBe(true);
	expect(duplicate.content[0]?.text).toContain("unique");

	const excessive = await tools.get("babysit_wait").execute(
		"excessive-wait",
		{ description: "Verify wait behavior", ids: Array.from({ length: 33 }, (_, index) => `job-${index}`) },
		undefined,
		undefined,
		ctx,
	);
	expect(excessive.isError).toBe(true);
	expect(excessive.content[0]?.text).toContain("at most 32");
});

test("invalid wait durations fail instead of becoming infinite waits", async () => {
	await expect(
		tools.get("babysit_wait").execute(
			"invalid-wait-timeout",
			{ description: "Verify wait behavior", id: "does-not-matter", timeout: "5minutes" },
			undefined,
			undefined,
			ctx,
		),
	).rejects.toThrow("Invalid timeout");
});

test("kill confirmation validates both backend acknowledgement and terminal state", () => {
	expect(validateKillResponse('{"killed":true}')).toBeNull();
	expect(validateKillResponse('{"killed":true,"confirmed":true}')).toBeNull();
	expect(validateKillResponse('{"killed":false}')).toContain("not confirmed");
	expect(validateKillResponse('{"killed":true,"confirmed":false}')).toContain("not confirmed");
	expect(validateKillResponse("not-json")).toContain("Invalid kill response");
	expect(isConfirmedTerminalState("killed")).toBe(true);
	expect(isConfirmedTerminalState("exited")).toBe(true);
	expect(isConfirmedTerminalState("running")).toBe(false);
	expect(isConfirmedTerminalState("dead")).toBe(false);

	expect(resolveKillConfirmation("job", "EPERM", "killed")).toEqual({
		confirmed: true,
		warning: "EPERM",
	});
	expect(resolveKillConfirmation("job", "already finished", "exited")).toEqual({
		confirmed: true,
		warning: "already finished",
	});
	expect(resolveKillConfirmation("job", "EPERM", "running")).toEqual({
		confirmed: false,
		error: "EPERM",
	});
	expect(resolveKillConfirmation("job", null, undefined)).toEqual({
		confirmed: false,
		error: "Kill could not be verified: session job disappeared.",
	});
	// No live worker is left to signal, so the session must still be dismissible.
	expect(resolveKillConfirmation("job", "session not found", "dead")).toEqual({
		confirmed: true,
		warning: "session not found",
	});
});

test("persisted remote states stay final", () => {
expect(persistedSession("job", "h", {})).toBeNull();
	expect(persistedSession("job", "h", { remoteTerminalState: "exited", remoteExitCode: 2 })).toEqual({
		id: "job",
		host: "h",
		state: "exited",
		alive: false,
		exit_code: 2,
		note: null,
	});
	expect(persistedSession("job", "h", { remoteTerminalState: "dead" })?.note).toContain("not in the babysit registry on h");
	const timed = persistedSession("job", "h", {
		remoteTerminalState: "exited",
		remoteTiming: { started_at: "2026-01-01T00:00:00Z", last_change: "2026-01-01T00:01:12Z" },
	});
	expect(processRuntime(timed!)).toBe("1m12s");
	expect(processRuntime({ ...timed!, last_change: "invalid" })).toBeUndefined();
	expect(processRuntime({ ...timed!, last_change: "2025-12-31T23:59:59Z" })).toBeUndefined();
});

test("clip enforces the complete byte limit at zero, exact, and overflow boundaries", () => {
	expect(clip("abc", 0)).toBe("");
	expect(clip("abc", 3)).toBe("abc");
	expect(Buffer.byteLength(clip("abcd", 3))).toBeLessThanOrEqual(3);
	expect(clip("x".repeat(8_000), 8_000)).toHaveLength(8_000);
	const overflow = clip(`始${"x".repeat(8_000)}終`, 8_000);
	expect(Buffer.byteLength(overflow)).toBeLessThanOrEqual(8_000);
	expect(overflow).toContain("bytes elided");
	expect(overflow).not.toContain("�");
});

test("completion notification payload policies are UTF-8 safe and bounded", () => {
	expect(summarizeNotificationCommand("printf 'a  b'\n\t&& printf 'c'")).toBe(
		"printf 'a  b'\\n\\t&& printf 'c'",
	);
	expect(summarizeNotificationCommand("before\x1b[31m\x00after")).toBe(
		"before\\x1B[31m\\x00after",
	);
	for (const command of ["x".repeat(2_000), `a${"界".repeat(2_000)}`]) {
		const preview = summarizeNotificationCommand(command);
		expect(Buffer.byteLength(preview)).toBeLessThanOrEqual(240);
		expect(preview).toEndWith("…");
		expect(preview).not.toContain("�");
	}
	expect(shouldInlineCompleteOutput(0, 0)).toBe(false);
	expect(shouldInlineCompleteOutput(1_999, 2_000)).toBe(true);
	expect(shouldInlineCompleteOutput(2_000, 2_000)).toBe(true);
	expect(shouldInlineCompleteOutput(2_001, 2_000)).toBe(false);
	expect(canRestoreNotificationAfterWait({ notified: true })).toBe(true);
	expect(
		canRestoreNotificationAfterWait({
			notified: true,
			killNotificationSuppressed: true,
		}),
	).toBe(false);
});

test("concurrent waits keep automatic notification reserved until every owner exits", () => {
	let state = transitionWaitReservation({}, "reserve");
	state = transitionWaitReservation(state, "reserve");
	expect(state).toMatchObject({ notified: true, waitReservations: 2 });

	state = transitionWaitReservation(state, "abandon");
	expect(state).toMatchObject({ notified: true, waitReservations: 1 });
	state = transitionWaitReservation(state, "claim");
	expect(state).toMatchObject({
		notified: true,
		waitReservations: 0,
		waitCompletionClaimed: true,
	});

	let timedOut = transitionWaitReservation({}, "reserve");
	timedOut = transitionWaitReservation(timedOut, "reserve");
	timedOut = transitionWaitReservation(timedOut, "abandon");
	timedOut = transitionWaitReservation(timedOut, "abandon");
	expect(timedOut).toMatchObject({ notified: false, waitReservations: 0 });
});

const completionNotice = (
	id: string,
	overrides: Partial<ProcessCompletionNotice> = {},
): ProcessCompletionNotice => ({
	id,
	exitCode: 0,
	success: true,
	status: "success",
	runtime: "3s",
	summary: `Process "${id}" completed successfully after 3s.`,
	command: `echo ${id}`,
	logPath: `/tmp/${id}/output.log`,
	output: `\n\nOutput:\n${id}-output`,
	...overrides,
});

test("completion notifications wait until the agent is idle", () => {
	expect(shouldDeferCompletionNotification(false)).toBe(true);
	expect(shouldDeferCompletionNotification(true)).toBe(false);
});

test("idle polling stops unless a worker or completion still needs attention", () => {
	const metadata = new Map([
		["pending", { kind: "process" as const, notified: false }],
		["done", { kind: "process" as const, notified: true }],
		["subagent-ready", { kind: "subagent" as const, promptOffset: 42 }],
		[
			"subagent-collected",
			{ kind: "subagent" as const, promptOffset: 42, subagentCollectedOffset: 42 },
		],
	]);
	const metaFor = (id: string) => metadata.get(id) ?? null;

	expect(shouldKeepPolling([], metaFor)).toBe(false);
	expect(shouldKeepPolling([{ id: "worker", state: "running" }], metaFor)).toBe(true);
	expect(shouldKeepPolling([{ id: "pending", state: "exited" }], metaFor)).toBe(true);
	expect(shouldKeepPolling([{ id: "done", state: "exited" }], metaFor)).toBe(false);
	expect(shouldKeepPolling([{ id: "subagent-ready", state: "killed" }], metaFor)).toBe(true);
	expect(shouldKeepPolling([{ id: "subagent-collected", state: "killed" }], metaFor)).toBe(false);
	expect(shouldKeepPollingAfterList({ sessions: [], error: "temporary failure" }, metaFor)).toBe(
		true,
	);
});

test("parallel background runs inherit one automatic notification group", () => {
	const entry = {
		type: "message",
		id: "abcd1234",
		message: {
			role: "assistant",
			content: [
				{ type: "toolCall", name: "babysit_run", arguments: { command: "npm test" } },
				{ type: "toolCall", name: "babysit_run", arguments: { command: "npm run lint" } },
				{ type: "toolCall", name: "read", arguments: { path: "README.md" } },
			],
		},
	};
	expect(automaticNotificationGroup(entry)).toBe("turn-abcd1234");
	(entry.message.content[0] as any).arguments.notificationGroup = "turn-abcd1234";
	expect(automaticNotificationGroup(entry)).toBe("turn-abcd1234");
	(entry.message.content[1] as any).arguments.foreground = true;
	expect(automaticNotificationGroup(entry)).toBeUndefined();
	(entry.message.content[1] as any).arguments.foreground = false;
	(entry.message.content[1] as any).arguments.notificationGroup = "explicit";
	expect(automaticNotificationGroup(entry)).toBeUndefined();
});

test("automatic notification groups exclude runs that never end or do not end the turn", () => {
	// A grouped completion waits for every running member: a server started
	// with timeout "none" next to a test run withheld the test's completion
	// for as long as the server lived.
	const entryWith = (second: Record<string, unknown>) => ({
		type: "message",
		id: "abcd1234",
		message: {
			role: "assistant",
			content: [
				{ type: "toolCall", name: "babysit_run", arguments: { command: "bun test", timeout: "10m" } },
				{ type: "toolCall", name: "babysit_run", arguments: { command: "bun run dev", ...second } },
			],
		},
	});
	expect(automaticNotificationGroup(entryWith({ timeout: "none" }))).toBeUndefined();
	expect(automaticNotificationGroup(entryWith({ timeout: " NONE " }))).toBeUndefined();
	expect(automaticNotificationGroup(entryWith({ continueAfterStart: true }))).toBeUndefined();
	expect(automaticNotificationGroup(entryWith({ timeout: "2d" }))).toBe("turn-abcd1234");
	expect(automaticNotificationGroup(entryWith({}))).toBe("turn-abcd1234");
	expect(joinsAutomaticNotificationGroup({ command: "bun run dev", timeout: "none" })).toBe(false);
	expect(joinsAutomaticNotificationGroup({ command: "bun test" })).toBe(true);
});

test("the tool_call hook leaves unbounded and continuing runs out of the turn's group", async () => {
	const leaf = {
		type: "message",
		id: "feed0001",
		message: {
			role: "assistant",
			content: [
				{ type: "toolCall", name: "babysit_run", arguments: { command: "bun test" } },
				{ type: "toolCall", name: "babysit_run", arguments: { command: "bun run lint" } },
				{ type: "toolCall", name: "babysit_run", arguments: { command: "bun run dev", timeout: "none" } },
			],
		},
	};
	const hookCtx = { ...interactiveCtx, sessionManager: { ...interactiveCtx.sessionManager, getLeafEntry: () => leaf } };
	const grouped = { command: "bun test" } as Record<string, unknown>;
	const server = { command: "bun run dev", timeout: "none" } as Record<string, unknown>;
	const continuing = { command: "bun run lint", continueAfterStart: true } as Record<string, unknown>;
	for (const input of [grouped, server, continuing]) {
		await hooks.get("tool_call")({ toolName: "babysit_run", input }, hookCtx);
	}
	expect(grouped.notificationGroup).toBe("turn-feed0001");
	expect(server.notificationGroup).toBeUndefined();
	expect(continuing.notificationGroup).toBeUndefined();
});

test("an explicit notification group requires a finite timeout", async () => {
	const result = await tools.get("babysit_run").execute(
		"grouped-server",
		{ description: "Start a grouped server", command: "sleep 1", timeout: "none", notificationGroup: "checks" },
		undefined,
		undefined,
		interactiveCtx,
	);
	expect(result.isError).toBe(true);
	expect(result.content[0]?.text).toContain("`notificationGroup` requires a finite timeout");
});

test("notification groups wait for every running member", () => {
	const metadata = new Map([
		["build", { kind: "process" as const, notificationGroup: "checks" }],
		["test", { kind: "process" as const, notificationGroup: "checks" }],
		["other", { kind: "process" as const, notificationGroup: "other" }],
	]);
	const metaFor = (id: string) => metadata.get(id) ?? null;
	const sessions = [
		{ id: "build", state: "exited" },
		{ id: "test", state: "running" },
		{ id: "other", state: "running" },
	] as any[];
	expect(isNotificationGroupReady(metadata.get("build")!, sessions, metaFor)).toBe(false);
	sessions[1]!.state = "exited";
	expect(isNotificationGroupReady(metadata.get("build")!, sessions, metaFor)).toBe(true);
	expect(isNotificationGroupReady({ kind: "process" } as any, sessions, metaFor)).toBe(true);
});

test("completion notification eligibility separates process exits and uncollected subagent tasks", () => {
	expect(shouldDeliverProcessCompletion({ kind: "process" })).toBe(true);
	expect(shouldDeliverProcessCompletion({ kind: "process", notified: true })).toBe(false);
	expect(shouldDeliverProcessCompletion({ kind: "process", notificationPaused: true })).toBe(
		false,
	);
	expect(shouldDeliverProcessCompletion({ kind: "subagent" })).toBe(false);
	expect(shouldDeliverProcessCompletion(null)).toBe(false);

	expect(shouldDeliverSubagentCompletion({ kind: "subagent", promptOffset: 7 })).toBe(true);
	expect(
		shouldDeliverSubagentCompletion({
			kind: "subagent",
			promptOffset: 7,
			subagentCollectedOffset: 7,
		}),
	).toBe(false);
	expect(
		shouldDeliverSubagentCompletion({
			kind: "subagent",
			promptOffset: 7,
			subagentNotifiedOffset: 7,
		}),
	).toBe(false);
	expect(shouldDeliverSubagentCompletion({ kind: "process" })).toBe(false);
});

test("GC removes only old roots without live supervisors", async () => {
	const rootBase = mkdtempSync(path.join(os.tmpdir(), "pi-babysit-gc-"));
	const currentRoot = path.join(rootBase, "current");
	mkdirSync(currentRoot, { recursive: true });
	const now = Date.now();
	const createRoot = (
		name: string,
		state: string,
		supervisorPid: number,
		ageDays: number,
		childPid?: number,
	) => {
		const root = path.join(rootBase, name);
		const session = path.join(root, "sessions", "job");
		mkdirSync(session, { recursive: true });
		writeFileSync(path.join(session, "status.json"), JSON.stringify({ state, child_pid: childPid }));
		writeFileSync(path.join(session, "meta.json"), JSON.stringify({ babysit_pid: supervisorPid }));
		writeFileSync(path.join(session, "output.log"), "payload");
		const at = new Date(now - ageDays * 86_400_000);
		for (const target of [
			path.join(session, "status.json"),
			path.join(session, "meta.json"),
			path.join(session, "output.log"),
			session,
			path.dirname(session),
			root,
		]) {
			utimesSync(target, at, at);
		}
		return root;
	};
	const old = createRoot("old", "exited", 0, 30);
	const createEmptyRoot = (name: string, ageDays: number, leased = false) => {
		const root = path.join(rootBase, name);
		mkdirSync(root, { recursive: true });
		if (leased) {
			writeFileSync(
				path.join(root, `.pi-babysit-active-${process.pid}-test.json`),
				JSON.stringify({ pid: process.pid, startedAt: now }),
			);
		}
		const at = new Date(now - ageDays * 86_400_000);
		for (const target of [
			...readdirSync(root).map((entry) => path.join(root, entry)),
			root,
		]) {
			utimesSync(target, at, at);
		}
		return root;
	};
	const emptyOld = createEmptyRoot("empty-old", 30);
	createEmptyRoot("empty-fresh", 1);
	createEmptyRoot("empty-leased", 30, true);
	createRoot("stale-running", "running", 99_999_999, 30);
	const locked = createRoot("locked", "exited", 0, 30);
	writeFileSync(path.join(locked, ".pi-babysit-gc.lock"), "busy");
	const lockedAt = new Date(now - 30 * 86_400_000);
	utimesSync(locked, lockedAt, lockedAt);
	createRoot("live", "running", process.pid, 30);
	createRoot("child-live", "running", 99_999_999, 30, process.pid);
	const leased = createRoot("leased", "exited", 0, 30);
	writeFileSync(
		path.join(leased, `.pi-babysit-active-${process.pid}-test.json`),
		JSON.stringify({ pid: process.pid }),
	);
	createRoot("fresh", "exited", 0, 1);
	createRoot("unknown-state", "mystery", 0, 30);
	try {
		// The preview runs through the child-process worker used by Pi.
		const preview = await runGcWorker({
			rootBase,
			currentRoot,
			olderThanMs: 14 * 86_400_000,
			dryRun: true,
			now,
		});
		expect(preview).toEqual(
			gcBabysitRoots({ rootBase, currentRoot, olderThanMs: 14 * 86_400_000, dryRun: true, now }),
		);
		expect(preview.candidates.sort()).toEqual(["empty-old", "locked", "old", "stale-running"]);
		expect(preview.skippedLive.sort()).toEqual([
			"child-live",
			"empty-leased",
			"leased",
			"live",
			"unknown-state",
		]);
		expect(readFileSync(path.join(old, "sessions", "job", "output.log"), "utf8")).toBe("payload");
		const removed = gcBabysitRoots({
			rootBase,
			currentRoot,
			olderThanMs: 14 * 86_400_000,
			dryRun: false,
			now,
		});
		expect(removed.deleted.sort()).toEqual(["empty-old", "old", "stale-running"]);
		expect(readFileSync(path.join(locked, "sessions", "job", "output.log"), "utf8")).toBe("payload");
		expect(() => readFileSync(path.join(old, "sessions", "job", "output.log"), "utf8")).toThrow();
		expect(() => readdirSync(emptyOld)).toThrow();
		expect(readFileSync(path.join(rootBase, "live", "sessions", "job", "output.log"), "utf8")).toBe("payload");
		expect(readdirSync(rootBase).some((name) => name.startsWith(".pi-babysit-gc-"))).toBe(false);
	} finally {
		rmSync(rootBase, { recursive: true, force: true });
	}
});

test("a single completion preserves the existing notification shape", () => {
	const message = buildProcessCompletionMessage([completionNotice("build")]);

	expect(message.content).not.toContain("processes completed:");
	expect(message.content).toContain("build-output");
	expect(message.details.id).toBe("build");
	expect(message.details.runtime).toBe("3s");
	expect(message.details.logPath).toBe("/tmp/build/output.log");
});

test("completion notifications aggregate all exits from one poll", () => {
	const message = buildProcessCompletionMessage([
		completionNotice("build"),
		completionNotice("test"),
	]);

	expect(message.content).toContain("2 processes completed:");
	expect(message.content).toContain('Process "build" completed successfully');
	expect(message.content).toContain('Process "test" completed successfully');
	expect(message.details.count).toBe(2);
	expect(message.details.processes.map(({ id }) => id)).toEqual(["build", "test"]);
	expect(message.details.status).toBe("success");
	expect(message.details.success).toBe(true);
});

test("completion batches report mixed outcomes and keep every log path when output is omitted", () => {
	const notices = [
		completionNotice("build", { output: `\n\nOutput:\n${"界".repeat(500)}` }),
		completionNotice("test", {
			exitCode: 1,
			success: false,
			status: "failed",
			summary: 'Process "test" exited with code 1 after 3s.',
			output: `\n\nOutput:\n${"x".repeat(500)}`,
		}),
	];
	const message = buildProcessCompletionMessage(notices, 700);

	expect(Buffer.byteLength(message.content)).toBeLessThanOrEqual(700);
	expect(message.content).not.toContain("�");
	expect(message.content).toContain("/tmp/build/output.log");
	expect(message.content).toContain("/tmp/test/output.log");
	expect(message.content).toContain("Output omitted from aggregate notification");
	expect(message.details.status).toBe("failed");
	expect(message.details.success).toBe(false);
});

test("oversized batches defer and leave later completions unacknowledged", () => {
	const notices = Array.from({ length: 100 }, (_, i) =>
		completionNotice(`process-${String(i).padStart(3, "0")}`),
	);
	const message = buildProcessCompletionMessage(notices);

	expect(Buffer.byteLength(message.content)).toBeLessThanOrEqual(8_000);
	expect(message.details.count).toBeGreaterThan(0);
	expect(message.details.count).toBeLessThan(notices.length);
	expect(message.details.totalCount).toBe(notices.length);
	expect(message.details.remainingCount).toBe(notices.length - message.details.count);
	expect(message.content).toContain("deferred to the next poll");

	const acknowledged: string[] = [];
	const sent = deliverProcessCompletionMessage(
		notices,
		() => {},
		(notice) => acknowledged.push(notice.id),
	);
	expect(sent).toBe(true);
	expect(acknowledged).toEqual(message.details.processes.map(({ id }) => id));
});

test("completion batch acknowledgement happens only after one successful send", () => {
	const notices = [completionNotice("build"), completionNotice("test")];
	const acknowledged: string[] = [];
	let sends = 0;
	const failed = deliverProcessCompletionMessage(
		notices,
		() => {
			sends++;
			throw new Error("pi is temporarily unavailable");
		},
		(notice) => acknowledged.push(notice.id),
	);
	expect(failed).toBe(false);
	expect(sends).toBe(1);
	expect(acknowledged).toEqual([]);

	const retried = deliverProcessCompletionMessage(
		notices,
		(message, options) => {
			sends++;
			expect(message.details.count).toBe(2);
			expect(options).toEqual({ triggerTurn: true, deliverAs: "steer" });
		},
		(notice) => acknowledged.push(notice.id),
	);
	expect(retried).toBe(true);
	expect(sends).toBe(2);
	expect(acknowledged).toEqual(["build", "test"]);
});

test("only a real Pi quit terminates babysit sessions", () => {
	expect(shouldTerminateSessionsOnShutdown("quit")).toBe(true);
	for (const reason of ["reload", "new", "resume", "fork", undefined]) {
		expect(shouldTerminateSessionsOnShutdown(reason)).toBe(false);
	}
});

test("Pi reload preserves workers and Pi quit terminates the sessions its commands started", async () => {
	const binary = process.env.PI_BABYSIT_CLI ?? "babysit";
	const sessionId = `shutdown-test-${Date.now()}-${sequence++}`;
	const lifecycleCtx = {
		...interactiveCtx,
		isIdle: () => true,
		sessionManager: { getSessionId: () => sessionId, getSessionFile: () => undefined },
	};
	const env = babysitEnv();
	const invoke = (args: string[]) => spawnSync(binary, args, { encoding: "utf8", env });
	const q = (value: string) => `'${value.replace(/'/g, `'\\''`)}'`;
	let parentId: string | undefined;
	let ids: string[] = [];

	try {
		await hooks.get("session_start")({ reason: "startup" }, lifecycleCtx);
		// A bounded tracked process whose command starts two detached sessions:
		// babysit records the process session as their parent.
		const nested = `${q(binary)} run -d --json --no-tty -- sleep 60`;
		const started = await tools.get("babysit_run").execute(
			"quit-parent",
			{ description: "Start nested work", name: `quit-parent-${sequence++}`, command: `${nested} && ${nested} && sleep 60`, pty: false, timeout: "10m", continueAfterStart: true },
			undefined,
			undefined,
			lifecycleCtx,
		);
		expect(started.isError, JSON.stringify(started)).toBeFalsy();
		parentId = babysitIdOf(started.details.logPath);
		for (let attempt = 0; attempt < 100 && ids.length < 2; attempt++) {
			const listing = spawnSync(binary, ["list", "--json", "--recent", "1h"], { encoding: "utf8", env, maxBuffer: 256 * 1024 * 1024 });
			const listed = JSON.parse(listing.stdout) as Array<{ id: string; parent?: string | null; state: string }>;
			ids = listed.filter((session) => session.parent === parentId && session.state === "running").map((session) => session.id);
			if (ids.length < 2) await new Promise((resolve) => setTimeout(resolve, 100));
		}
		expect(ids.length).toBe(2);

		await hooks.get("session_shutdown")({ reason: "reload" });
		for (const id of [...ids, parentId]) {
			const status = invoke(["status", "-s", id, "--json"]);
			expect(status.status).toBe(0);
			expect(JSON.parse(status.stdout).status.state).toBe("running");
		}

		await hooks.get("session_start")({ reason: "reload" }, lifecycleCtx);
		await hooks.get("session_shutdown")({ reason: "quit" });
		for (const id of ids) {
			const status = invoke(["status", "-s", id, "--json"]);
			expect(status.status).toBe(0);
			const persisted = JSON.parse(status.stdout).status;
			expect(["killed", "exited"]).toContain(persisted.state);
			expect(persisted.child_pid).toBeNull();
		}
		// The bounded process itself ends on its own and is left running.
		expect(JSON.parse(invoke(["status", "-s", parentId, "--json"]).stdout).status.state).toBe("running");
	} finally {
		for (const id of [...ids, ...(parentId ? [parentId] : [])]) invoke(["kill", "-s", id, "--json"]);
		rmSync(metadataRoot(), { recursive: true, force: true });
	}
});

test("attached foreground abort terminates while detached foreground abort preserves the process", async () => {
	const runWithAbort = async (lifecycle?: "attached" | "detached") => {
		const controller = new AbortController();
		const timer = setTimeout(() => controller.abort(), 200);
		const label = lifecycle ?? "default";
		try {
			return await tools.get("babysit_run").execute(
				`abort-${label}-${Date.now()}-${sequence++}`,
				{
					description: "Check abort lifecycle",
					name: `abort-${label}-${Date.now()}-${sequence++}`,
					command: "sleep 60",
					pty: false,
					foreground: true,
					...(lifecycle ? { lifecycle } : {}),
				},
				controller.signal,
				undefined,
				interactiveCtx,
			);
		} finally {
			clearTimeout(timer);
		}
	};

	const attached = await runWithAbort();
	expect(attached.isError).toBe(true);
	expect(attached.content[0]?.text).toContain("attached lifecycle cleanup confirmed terminal state");
	const attachedStatus = await tools.get("babysit_check").execute(
		"check-attached-abort",
		{ description: "Verify check behavior", id: attached.details.id },
		undefined,
		undefined,
		ctx,
	);
	expect(attachedStatus.details.status.state).not.toBe("running");
	const binary = process.env.PI_BABYSIT_CLI ?? "babysit";
	const persisted = spawnSync(binary, ["status", "-s", babysitIdOf(attached.details.logPath), "--json"], {
		encoding: "utf8",
		env: babysitEnv(),
	});
	expect(persisted.status).toBe(0);
	expect(JSON.parse(persisted.stdout).status.child_pid).toBeNull();

	const detached = await runWithAbort("detached");
	try {
		expect(detached.isError).toBe(true);
		expect(detached.content[0]?.text).toContain("was interrupted");
		const detachedStatus = await tools.get("babysit_check").execute(
			"check-detached-abort",
			{ description: "Verify check behavior", id: detached.details.id },
			undefined,
			undefined,
			ctx,
		);
		expect(detachedStatus.details.status.state).toBe("running");
	} finally {
		await tools.get("babysit_kill").execute(
			"cleanup-detached-abort",
			{ description: "Verify kill behavior", id: detached.details.id },
			undefined,
			undefined,
			ctx,
		);
	}
});

test("babysit_kill returns success only after terminal state is persisted", async () => {
	const binary = process.env.PI_BABYSIT_CLI ?? "babysit";
	const started = await tools.get("babysit_run").execute(
		"start-for-kill-test",
		{ description: "Check kill persistence", name: `kill-test-${Date.now()}-${sequence++}`, command: "sleep 60", pty: false, continueAfterStart: true },
		undefined,
		undefined,
		interactiveCtx,
	);
	expect(started.isError).not.toBe(true);
	const id = started.details.id as string;
	const bsId = babysitIdOf(started.details.logPath);
	try {
		const result = await tools.get("babysit_kill").execute(
			"test",
			{ description: "Verify kill behavior", id },
			undefined,
			undefined,
			ctx,
		);
		expect(result.isError).not.toBe(true);
		expect(result.content[0]?.text).toContain("confirmed");
		expect(["killed", "exited"]).toContain(result.details.status);

		const checked = spawnSync(binary, ["status", "-s", bsId, "--json"], {
			encoding: "utf8",
			env: babysitEnv(),
		});
		expect(checked.status).toBe(0);
		const status = JSON.parse(checked.stdout).status;
		expect(["killed", "exited"]).toContain(status.state);
		expect(status.child_pid).toBeNull();
	} finally {
		spawnSync(binary, ["kill", "-s", bsId, "--json"], {
			stdio: "ignore",
			env: babysitEnv(),
		});
		rmSync(babysitSessionDir(bsId), { recursive: true, force: true });
		rmSync(metaFile(id), { force: true });
	}
});


test("built-in bash is removed from the active tool set", async () => {
	const active = ["read", "bash", "babysit_run", "write"];
	expect(activeToolsWithoutDirectBash(active)).toEqual([
		"read",
		"babysit_run",
		"write",
	]);

	activeToolNames = [...active];
	await hooks.get("session_start")(
		{},
		{
			hasUI: false,
			cwd: process.cwd(),
			isIdle: () => true,
			sessionManager: { getSessionId: () => "active-tools-test" },
		},
	);
	expect(activeToolNames).toEqual(["read", "babysit_run", "write"]);
	await hooks.get("session_shutdown")();
});

test("tool hook applies automatic groups to sibling background runs", async () => {
	const hook = hooks.get("tool_call");
	const calls: Array<{
		type: string;
		name: string;
		arguments: { command: string; notificationGroup?: string };
	}> = [
		{ type: "toolCall", name: "babysit_run", arguments: { command: "npm test" } },
		{ type: "toolCall", name: "babysit_run", arguments: { command: "npm run lint" } },
	];
	const entry = {
		type: "message",
		id: "facefeed",
		message: { role: "assistant", content: calls },
	};
	await hook(
		{ toolName: "babysit_run", input: calls[0]!.arguments },
		{ sessionManager: { getLeafEntry: () => entry } },
	);
	await hook(
		{ toolName: "babysit_run", input: calls[1]!.arguments },
		{ sessionManager: { getLeafEntry: () => entry } },
	);
	expect(calls[0]!.arguments.notificationGroup).toBe("turn-facefeed");
	expect(calls[1]!.arguments.notificationGroup).toBe("turn-facefeed");
});

test("tool hook redirects every shell command to babysit_run if bash is re-enabled", async () => {
	const hook = hooks.get("tool_call");
	for (const command of ["ls -la", "git diff", "pwd", "tail -n 40 /tmp/build.log"]) {
		const blocked = await hook({ toolName: "bash", input: { command } });
		expect(blocked.block).toBe(true);
		expect(blocked.reason).toContain("babysit_run");
		expect(blocked.reason).toContain(command);
	}
});

test("small process output is returned with metadata and a log path", async () => {
	const result = await run("printf '\\160\\162\\151\\166\\141\\164\\145\\055\\157\\165\\164\\160\\165\\164\\055\\154\\151\\156\\145\\012'");
	const text = result.content[0]?.text ?? "";

	expect(result.isError).toBe(false);
	expect(text).toContain("completed successfully");
	expect(text).toContain(`Log: ${result.details.logPath}`);
	expect(text).toContain("private-output-line");
	expect(readFileSync(path.join(babysitSessionDir(babysitIdOf(result.details.logPath)), "output.log"), "utf8")).toContain("private-output-line");
});

test("foreground process mode returns a long command result in one tool call", async () => {
	const name = `foreground-test-${Date.now()}-${sequence++}`;
	const started = Date.now();
	const result = await tools.get("babysit_run").execute(
		name,
		{
			name,
			description: "Check foreground completion",
			command: "sleep 2.2; printf 'foreground-done\\n'",
			pty: false,
			foreground: true,
			timeout: "10s",
		},
		undefined,
		undefined,
		interactiveCtx,
	);
	const text = result.content[0]?.text ?? "";
	expect(Date.now() - started).toBeGreaterThanOrEqual(2_000);
	expect(result.isError).not.toBe(true);
	expect(result.details.status).toBe("success");
	expect(result.details.runtime).toMatch(/^\d+s$/);
	expect(text).toContain(`completed successfully after ${result.details.runtime}.`);
	expect(text).toContain("foreground-done");
	expect(text).not.toContain("[notify-on-exit]");
});

test("parallel foreground processes never report a running child as terminated", async () => {
	const prefix = `parallel-foreground-${Date.now()}-${sequence++}`;
	const results = await Promise.all(
		Array.from({ length: 4 }, (_, index) =>
			tools.get("babysit_run").execute(
				`${prefix}-${index}`,
				{
					name: `${prefix}-${index}`,
					description: "Check parallel foreground completion",
					command: `sleep 0.${index + 2}; printf 'parallel-${index}-done\\n'`,
					pty: false,
					foreground: true,
					timeout: "10s",
				},
				undefined,
				undefined,
				interactiveCtx,
			),
		),
	);

	for (const [index, result] of results.entries()) {
		const text = result.content[0]?.text ?? "";
		expect(result.isError).not.toBe(true);
		expect(result.details.status).toBe("success");
		expect(text).toContain(`parallel-${index}-done`);
		expect(text).not.toContain("exited with code ?");
	}
});

test("foreground mode filters noisy output without a second check turn", async () => {
	const name = `foreground-filter-${Date.now()}-${sequence++}`;
	const result = await tools.get("babysit_run").execute(
		name,
		{
			name,
			description: "Check output filtering",
			command: "python3 -c \"print('noise\\n' * 5000); print('IMPORTANT final')\"",
			pty: false,
			foreground: true,
			returnPattern: "IMPORTANT",
			returnLines: 5,
			maxBytes: 1_500,
		},
		undefined,
		undefined,
		interactiveCtx,
	);
	const text = result.content[0]?.text ?? "";
	expect(result.isError).not.toBe(true);
	expect(text).toContain("IMPORTANT final");
	expect(text.split("Selected output").at(-1)).not.toContain("noise");
	expect(Buffer.byteLength(text)).toBeLessThan(2_000);

	// returnPattern is a Rust regex: `(?i)` is valid there although JavaScript's
	// RegExp rejects it, which used to refuse the run before it started.
	const rustSyntax = await tools.get("babysit_run").execute(
		`${name}-rust`,
		{ name: `${name}-rust`, description: "Check a Rust output filter", command: "printf 'noise\\nIMPORTANT final\\n'", pty: false, foreground: true, returnPattern: "(?i)important" },
		undefined,
		undefined,
		interactiveCtx,
	);
	expect(rustSyntax.isError).not.toBe(true);
	expect(rustSyntax.content[0]?.text).toContain("IMPORTANT final");
	expect(rustSyntax.content[0]?.text.split("Selected output").at(-1)).not.toContain("noise");

	const invalid = await tools.get("babysit_run").execute(
		"invalid-filter",
		{ description: "Check invalid output filter", name: "invalid-filter", command: "printf never", foreground: true, returnPattern: "[" },
		undefined,
		undefined,
		interactiveCtx,
	);
	expect(invalid.content[0]?.text).toContain("Output filter failed (returnPattern is a Rust regex)");
	expect(invalid.content[0]?.text).toContain("invalid --grep regex");
});

test("run deadlines default to 60s for processes and 15m for subagents", () => {
	for (const waitsInline of [false, true]) {
		expect(resolveRunTimeout(undefined, false, waitsInline)).toBe("60s");
		expect(resolveRunTimeout(undefined, true, waitsInline)).toBe("15m");
		for (const [input, expected] of [["10m", "10m"], [" 2 H ", "2h"], ["500ms", "500ms"], ["30", "30s"], ["1D", "1d"]]) {
			expect(resolveRunTimeout(input, false, waitsInline)).toBe(expected);
		}
	}
});

test("unlimited run deadlines require explicit none and background execution", () => {
	for (const isSubagent of [false, true]) {
		expect(resolveRunTimeout("none", isSubagent, false)).toBe("none");
		expect(resolveRunTimeout(" NONE ", isSubagent, false)).toBe("none");
		expect(() => resolveRunTimeout("none", isSubagent, true)).toThrow("requires a background run");
		for (const value of ["", " ", "0", "0s", "00ms", "0m", "off", "never", "-1s", "1.5s", "10minutes", "9007199254740992h"]) {
			for (const waitsInline of [false, true]) {
				expect(() => resolveRunTimeout(value, isSubagent, waitsInline)).toThrow("Invalid timeout");
			}
		}
	}
});

// An agent may take `timeout: "none"` even when its first answer is waited
// for inline: the wait ends with the answer, not the session (fake scenarios
// in peer-agents.test.ts start one).
test("inline runs reject unbounded timeouts before starting a process", async () => {
	for (const context of [ctx, interactiveCtx]) {
		for (const foreground of [false, true]) {
			if (context.hasUI && !foreground) continue;
			await expect(tools.get("babysit_run").execute(
				"reject-unbounded-run",
				{ description: "Reject an unbounded inline run", command: "sleep 60", foreground, timeout: "none" },
				undefined, undefined, context,
			)).rejects.toThrow("requires a background run");
		}
	}
});

test("foreground mode lets the supervisor own the absolute timeout boundary", async () => {
	const name = `foreground-timeout-${Date.now()}-${sequence++}`;
	const result = await tools.get("babysit_run").execute(
		name,
		{
			name,
			description: "Check foreground timeout",
			command: "sleep 10",
			pty: false,
			foreground: true,
			timeout: "1s",
		},
		undefined,
		undefined,
		interactiveCtx,
	);
	const text = result.content[0]?.text ?? "";
	expect(result.isError).toBe(true);
	expect(result.details.status).not.toBe("running");
	expect(text).not.toContain("wait timed out");
	expect(text).toContain(`Log: ${result.details.logPath}`);
});

test("parallel sessions requesting one name receive unique stable ids", async () => {
	const name = `parallel-name-${Date.now()}-${sequence++}`;
	const [first, second] = await Promise.all([
		run("sleep 0.1", { name }),
		run("sleep 0.1", { name }),
	]);
	expect(new Set([first.details.id, second.details.id]).size).toBe(2);
	expect([first.details.id, second.details.id].sort()).toEqual([name, `${name}-2`].sort());
});

test("babysit_check searches a session log with bounded latest matches", async () => {
	const result = await run(
		"python3 -c \"print('\\\\n'.join(f'ERROR {i}' for i in range(205))); print('INFO ignored')\"",
	);
	const before = await tools.get("babysit_check").execute("test", { description: "Verify check behavior",});
	const checked = await tools.get("babysit_check").execute("test", { description: "Verify check behavior",
		id: result.details.id,
		pattern: "ERROR",
		lines: 500,
		maxBytes: 24_000,
	});
	const after = await tools.get("babysit_check").execute("test", { description: "Verify check behavior",});
	const allSessions = await tools.get("babysit_check").execute("test", { description: "Verify check behavior", state: "all" });
	const noSubagents = await tools.get("babysit_check").execute("test", { description: "Verify check behavior",
		state: "all",
		kind: "subagent",
	});
	const text = checked.content[0]?.text ?? "";
	const matches = text.split("\n").filter((line: string) => /^ERROR /.test(line));

	expect(checked.isError).not.toBe(true);
	expect(after.details.sessions.map((session: { id: string }) => session.id)).toEqual(
		before.details.sessions.map((session: { id: string }) => session.id),
	);
	expect(after.details.sessions.some((session: { id: string }) => session.id === result.details.id)).toBe(false);
	expect(allSessions.details.sessions.some((session: { id: string }) => session.id === result.details.id)).toBe(true);
	expect(allSessions.content[0]?.text).toContain(result.details.id);
	expect(noSubagents.content[0]?.text).toContain('kind: "all"');
	expect(noSubagents.content[0]?.text).not.toContain('state: "all" to widen');
	expect(matches).toHaveLength(200);
	expect(matches[0]).toEndWith("ERROR 5");
	expect(matches.at(-1)).toEndWith("ERROR 204");
	expect(text).not.toContain("INFO ignored");

	const invalid = await tools.get("babysit_check").execute("test", { description: "Verify check behavior",
		id: result.details.id,
		pattern: "[",
	});
	expect(invalid.isError).toBe(true);
	expect(invalid.content[0]?.text).toContain("invalid --grep regex");

	const missing = await tools.get("babysit_check").execute("test", { description: "Verify check behavior",
		id: "definitely-not-a-session",
		pattern: "ERROR",
	});
	expect(missing.isError).toBe(true);
	expect(missing.content[0]?.text).toContain("No session definitely-not-a-session on this machine");

	unlinkSync(path.join(babysitSessionDir(babysitIdOf(result.details.logPath)), "output.log"));
	const missingLog = await tools.get("babysit_check").execute("test", { description: "Verify check behavior",
		id: result.details.id,
		pattern: "ERROR",
	});
	// babysit reads a deleted log as empty output.
	expect(missingLog.isError).not.toBe(true);
	expect(missingLog.content[0]?.text).not.toContain("ERROR 204");
});


test("failed commands persist their error bit through Pi's tool_result hook", async () => {
	const result = await run("printf '\\146\\141\\151\\154\\055\\144\\145\\164\\141\\151\\154\\012' >&2; exit 7");
	const text = result.content[0]?.text ?? "";
	const patch = await hooks.get("tool_result")({
		toolCallId: result.details.id,
		toolName: "babysit_run",
		content: result.content,
		details: result.details,
		isError: false,
	});

	expect(result.isError).toBe(true);
	expect(patch).toEqual({ isError: true });
	expect(result.details.runtime).toMatch(/^\d+s$/);
	expect(text).toContain(`exited with code 7 after ${result.details.runtime}.`);
	expect(text).toContain("fail-detail");
	expect(readFileSync(path.join(babysitSessionDir(babysitIdOf(result.details.logPath)), "output.log"), "utf8")).toContain("fail-detail");
});

test("unexpected worker loss is diagnosed without replaying by default", async () => {
	const marker = `/tmp/pi-babysit-no-retry-${process.pid}-${Date.now()}`;
	const result = await run(`printf x >> ${marker}; kill -9 $PPID; sleep 1`);
	const text = result.content[0]?.text ?? "";

	expect(result.isError).toBe(true);
	expect(result.details.retried).toBe(false);
	expect(text).toContain("worker-dead");
	expect(text).toContain("supervisor disappeared without recording an exit");
	expect(readFileSync(marker, "utf8")).toBe("x");
});

test("opt-in retry recovers once from startup worker death", async () => {
	const marker = `/tmp/pi-babysit-retry-${process.pid}-${Date.now()}`;
	const command = `if test ! -e ${marker}; then touch ${marker}; kill -9 $PPID; sleep 1; else printf 'retry-recovered\\n'; fi`;
	const result = await run(command, { retryOnWorkerDeath: true });
	const text = result.content[0]?.text ?? "";

	expect(result.isError).toBe(false);
	expect(result.details.retried).toBe(true);
	expect(text).toContain("Retried once");
	expect(text).toContain("retry-recovered");
});

test("opt-in retry is limited to one failed retry", async () => {
	const result = await run("kill -9 $PPID; sleep 1", { retryOnWorkerDeath: true });
	const text = result.content[0]?.text ?? "";

	expect(result.isError).toBe(true);
	expect(result.details.retried).toBe(true);
	expect(text).toContain("Retried once");
	expect(text).toContain("worker-dead");
});

test("large output stays out of the run result and remains available through bounded check", async () => {
	const result = await run("python3 -c \"print(chr(120) * 20000); print(''.join(map(chr,[76,65,83,84,45,77,65,82,75,69,82])))\"");
	const text = result.content[0]?.text ?? "";

	expect(Buffer.byteLength(text)).toBeLessThan(1000);
	expect(text).not.toContain("LAST-MARKER");

	const checked = await tools.get("babysit_check").execute("test", { description: "Verify check behavior", id: result.details.id, lines: 2 });
	const checkedText = checked.content[0]?.text ?? "";
	expect(checkedText).toContain("LAST-MARKER");
	expect(checkedText).toContain("bytes elided");
	expect(Buffer.byteLength(checkedText)).toBeLessThanOrEqual(4_000);
	const tighter = await tools.get("babysit_check").execute("test", { description: "Verify check behavior",
		id: result.details.id,
		lines: 2,
		maxBytes: 1_500,
	});
	expect(Buffer.byteLength(tighter.content[0]?.text ?? "")).toBeLessThanOrEqual(1_500);
});

test("process checks bound huge command metadata without crowding out recent output", async () => {
	const result = await run(`printf '${"x".repeat(20_000)}' >/dev/null; printf 'CHECK-TAIL-MARKER\\n'`);
	const checked = await tools.get("babysit_check").execute("test", { description: "Verify check behavior",
		id: result.details.id,
		lines: 2,
	});
	const text = checked.content[0]?.text ?? "";

	expect(checked.isError).not.toBe(true);
	expect(text).toContain("CHECK-TAIL-MARKER");
	expect(text).toContain("command:");
	expect(Buffer.byteLength(text)).toBeLessThan(1_000);
});

test("pending finished subagents keep their parsed progress across polls", () => {
	const cache = new Map([
		["working", 1],
		["pending", 2],
		["settled", 3],
	]);
	const removed = pruneTerminalSessionCache(
		cache,
		[
			{ id: "working", state: "running" },
			{ id: "pending", state: "exited" },
			{ id: "settled", state: "exited" },
		],
		new Set(["pending"]),
	);
	expect(removed).toBe(1);
	expect([...cache.keys()]).toEqual(["working", "pending"]);
});

test("settled sessions have nothing left to notify or collect", () => {
	expect(isSettledSession(null)).toBe(true);
	expect(isSettledSession({ kind: "process", notified: true })).toBe(true);
	expect(isSettledSession({ kind: "process", notificationPaused: true })).toBe(true);
	expect(isSettledSession({ kind: "process" })).toBe(false);
	expect(isSettledSession({ kind: "subagent", promptOffset: 7, subagentCollectedOffset: 7 })).toBe(true);
	expect(isSettledSession({ kind: "subagent", promptOffset: 7, subagentCollectedOffset: 3 })).toBe(false);
});

test("remote host backoff is free for transient failures, then exponential and capped", () => {
	expect([1, 2, 3, 4, 5, 6, 7, 20].map(registryBackoffDelayMs)).toEqual([
		0, 0, 5_000, 10_000, 20_000, 40_000, 60_000, 60_000,
	]);
});

test("poller sleeps only when every pending session is on a backed-off host", () => {
	const meta = (id: string) =>
		({
			"done": { kind: "process" as const, notified: true },
			"remote-a": { kind: "process" as const, host: "a" },
			"remote-b": { kind: "process" as const, host: "b" },
		})[id] ?? null;
	const backoff = (host: string) => ({ a: 2_000, b: 5_000 })[host];
	const unknown = (id: string, host: string) => ({ id, host, state: "running", transportError: "down" });
	expect(pollDeferredUntil([], meta, backoff, 1_000)).toBe(0);
	expect(
		pollDeferredUntil([unknown("remote-a", "a"), unknown("remote-b", "b"), { id: "done", state: "exited" }], meta, backoff, 1_000),
	).toBe(2_000);
	// A local running session or an expired backoff means normal polling.
	expect(pollDeferredUntil([unknown("remote-a", "a"), { id: "local", state: "running" }], meta, backoff, 1_000)).toBe(0);
	expect(pollDeferredUntil([unknown("remote-a", "a")], meta, backoff, 2_000)).toBe(0);
	// Reachable remote sessions are polled normally even if the host had failures before.
	expect(pollDeferredUntil([{ id: "remote-a", host: "a", state: "running" }], meta, backoff, 1_000)).toBe(0);
});

test("babysit's transient starting state is live work, not an exit", () => {
	expect(normalizeSession({ id: "a", state: "starting", alive: true }).state).toBe("running");
	expect(normalizeSession({ id: "a", state: "starting" }).state).toBe("running");
	expect(normalizeSession({ id: "a", state: "starting", alive: false, exit_code: null }).state).toBe("dead");
	expect(normalizeSession({ id: "a", state: "running", alive: false, exit_code: 3 }).state).toBe("exited");
	expect(normalizeSession({ id: "a", state: "killed", alive: false, exit_code: 130 }).state).toBe("killed");
});

test("steering tracker reports only queued steering, never follow-ups or cleared input", () => {
	const tracker = createSteeringTracker();
	let queued = true;
	const session = { hasPendingMessages: () => queued };
	expect(tracker.pending(session)).toBe(false);
	tracker.onInput({ streamingBehavior: "followUp" });
	tracker.onInput({ streamingBehavior: undefined });
	expect(tracker.pending(session)).toBe(false);

	tracker.onInput({ streamingBehavior: "steer" });
	expect(tracker.pending(session)).toBe(true);
	expect(tracker.pending(undefined)).toBe(false);
	// Handled by another input hook, or cleared by abort/clear_queue.
	queued = false;
	expect(tracker.pending(session)).toBe(false);
	queued = true;
	tracker.onMessageStart({ message: { role: "assistant" } });
	expect(tracker.pending(session)).toBe(true);
	tracker.onMessageStart({ message: { role: "user" } });
	expect(tracker.pending(session)).toBe(false);

	// One-at-a-time steering keeps reporting until every message is delivered.
	tracker.onInput({ streamingBehavior: "steer" });
	tracker.onInput({ streamingBehavior: "steer" });
	tracker.onMessageStart({ message: { role: "user" } });
	expect(tracker.pending(session)).toBe(true);
	tracker.onSettled();
	expect(tracker.pending(session)).toBe(false);
	tracker.onMessageStart({ message: { role: "user" } });
	tracker.onInput({ streamingBehavior: "steer" });
	expect(tracker.pending(session)).toBe(true);
});

test("steering tracker counts this pi's own custom steering until that message is delivered", () => {
	const tracker = createSteeringTracker();
	const session = { hasPendingMessages: () => true };
	tracker.onCustomSteer("pi-babysit-limit");
	expect(tracker.pending(session)).toBe(true);
	// Other custom messages (process notifications) do not release it.
	tracker.onMessageStart({ message: { role: "custom", customType: "babysit-notification" } });
	expect(tracker.pending(session)).toBe(true);
	tracker.onMessageStart({ message: { role: "custom", customType: "pi-babysit-limit" } });
	expect(tracker.pending(session)).toBe(false);
	// A delivered custom message without a pending count changes nothing.
	tracker.onInput({ streamingBehavior: "steer" });
	tracker.onMessageStart({ message: { role: "custom", customType: "pi-babysit-limit" } });
	expect(tracker.pending(session)).toBe(true);
	tracker.onSettled();
	tracker.onCustomSteer("pi-babysit-limit");
	tracker.onSettled();
	expect(tracker.pending(session)).toBe(false);
});

test("steering interruption derives a wait signal without masking caller aborts", async () => {
	let pending = false;
	const outer = new AbortController();
	const watched = interruptOnSteering(outer.signal, () => pending, 10);
	await Bun.sleep(40);
	expect(watched.signal.aborted).toBe(false);
	pending = true;
	await Bun.sleep(40);
	expect(watched.signal.aborted).toBe(true);
	expect(watched.steered()).toBe(true);
	expect(outer.signal.aborted).toBe(false);
	watched.dispose();

	const immediate = interruptOnSteering(undefined, () => true, 10_000);
	expect([immediate.signal.aborted, immediate.steered()]).toEqual([true, true]);
	immediate.dispose();

	const caller = new AbortController();
	const aborted = interruptOnSteering(caller.signal, () => false, 10);
	caller.abort();
	expect([aborted.signal.aborted, aborted.steered()]).toEqual([true, false]);
	aborted.dispose();

	const preAborted = new AbortController();
	preAborted.abort();
	const both = interruptOnSteering(preAborted.signal, () => true, 10);
	expect([both.signal.aborted, both.steered()]).toEqual([true, false]);
	both.dispose();

	let checks = 0;
	const disposed = interruptOnSteering(undefined, () => (checks++, false), 5);
	disposed.dispose();
	const before = checks;
	await Bun.sleep(30);
	expect(checks).toBe(before);
});

test("babysit_wait returns early for queued steering, not follow-ups, and leaves sessions running", async () => {
	const binary = process.env.PI_BABYSIT_CLI ?? "babysit";
	const start = async (label: string, command: string) => {
		const started = await tools.get("babysit_run").execute(
			`start-steer-${label}`,
			{
				description: "Start steering wait target",
				name: `steer-${label}-${Date.now()}-${sequence++}`,
				command,
				pty: false,
				continueAfterStart: true,
			},
			undefined,
			undefined,
			interactiveCtx,
		);
		expect(started.isError).not.toBe(true);
		return started.details as { id: string; logPath: string };
	};
	const target = await start("process", "sleep 60");
	const subagent = await start("subagent", "sleep 60");
	const quick = await start("quick", "printf steering-quick-done");
	// A worker whose RPC stream never settles exercises the subagent wait path.
	patchMeta(subagent.id, { kind: "subagent", task: "steering test", promptOffset: 0 });
	const bsIds = new Map([target, subagent].map((details) => [details.id, babysitIdOf(details.logPath)]));

	let pending = false;
	const waitCtx = { ...ctx, hasPendingMessages: () => pending };
	const wait = (params: Record<string, unknown>) =>
		tools.get("babysit_wait").execute(
			`steer-wait-${sequence++}`,
			{ description: "Verify steering interrupts waits", ...params },
			undefined,
			undefined,
			waitCtx,
		);
	const queue = (streamingBehavior: "steer" | "followUp") => {
		hooks.get("input")({ type: "input", text: "change of plan", source: "rpc", streamingBehavior });
		pending = true;
	};
	const steerSoon = () => setTimeout(() => queue("steer"), 300);
	const deliver = () => {
		hooks.get("message_start")({ type: "message_start", message: { role: "user", content: [] } });
		pending = false;
	};
	const state = (id: string) =>
		JSON.parse(
			spawnSync(binary, ["status", "-s", bsIds.get(id)!, "--json"], {
				encoding: "utf8",
				env: babysitEnv(),
			}).stdout,
		).status.state;

	try {
		// Pi delivers a follow-up only after the agent stops: it must not interrupt.
		queue("followUp");
		const followUp = await wait({ id: target.id, timeout: "1s" });
		expect(followUp.details).toMatchObject({ timedOut: true, interrupted: false });
		pending = false;

		for (const id of [target.id, subagent.id]) {
			const started = Date.now();
			steerSoon();
			const result = await wait({ id });
			expect(Date.now() - started).toBeLessThan(10_000);
			expect(result.isError).toBe(false);
			expect(result.details).toMatchObject({ interrupted: true, steeringPending: true, completions: [] });
			expect(result.content[0].text).toContain("a steering message is pending");
			expect(result.content[0].text).toContain(`${id} is still running`);
			deliver();
		}

		// A multi-wait still reports sessions that finished before the steering.
		steerSoon();
		const all = await wait({ ids: [quick.id, target.id], mode: "all" });
		expect(all.isError).toBe(false);
		expect(all.details.steeringPending).toBe(true);
		expect(all.details.results).toEqual([
			{ id: quick.id, kind: "exited", ok: true },
			{ id: target.id, kind: "interrupted", ok: false },
		]);
		expect(all.content[0].text).toContain("steering-quick-done");
		expect(all.content[0].text).toContain(`${target.id} is still running`);
		deliver();

		steerSoon();
		const any = await wait({ ids: [target.id, subagent.id], mode: "any" });
		expect(any.isError).toBe(false);
		expect(any.details).toMatchObject({ steeringPending: true, remaining: [target.id, subagent.id] });
		deliver();

		// Steering queued before the wait starts returns at once, but a session
		// that already finished is reported rather than called "still running".
		queue("steer");
		const immediate = await wait({ id: target.id, timeout: "30s" });
		expect(immediate.details.steeringPending).toBe(true);
		const finished = await wait({ id: quick.id });
		expect(finished.details.steeringPending).toBeUndefined();
		expect(finished.content[0].text).toContain("completed successfully");
		deliver();

		// Once the steering is delivered, a remaining follow-up does not interrupt.
		queue("followUp");
		const afterDelivery = await wait({ id: target.id, timeout: "500ms" });
		expect(afterDelivery.details.timedOut).toBe(true);
		pending = false;

		expect([state(target.id), state(subagent.id)]).toEqual(["running", "running"]);
	} finally {
		pending = false;
		hooks.get("message_start")({ type: "message_start", message: { role: "user", content: [] } });
		for (const id of [target.id, subagent.id]) {
			spawnSync(binary, ["kill", "-s", bsIds.get(id)!, "--json"], { env: babysitEnv() });
		}
	}
}, 60_000);

test("GC keeps roots with a live session started there (current, owner or namespaced metadata) and ignores references", () => {
	const binary = process.env.PI_BABYSIT_CLI ?? "babysit";
	const rootBase = mkdtempSync(path.join(os.tmpdir(), "babysit-gc-live-"));
	const name = `gc-live-${Date.now()}-${sequence++}`;
	const env = babysitEnv();
	const gc = () => gcBabysitRoots({ rootBase, currentRoot: "none", olderThanMs: 0, dryRun: false, now: Date.now() + 1e9, babysitBin: binary });
	const job = `${name}-job`;
	const writeRoot = (root: string, meta: Record<string, unknown>, babysitSessionId?: string) => {
		mkdirSync(path.join(rootBase, root, "meta"), { recursive: true });
		writeFileSync(path.join(rootBase, root, "meta", "job.json"), JSON.stringify(meta));
		if (babysitSessionId) writeFileSync(path.join(rootBase, root, ROOT_SESSION_FILE), JSON.stringify({ babysitSessionId }));
	};
	try {
		// The same live session: started by the root's pi (its recorded parent is
		// the babysit session that pi ran as), by older versions (owner and
		// namespaced metadata), and as references that must not keep their roots
		// (another parent, none, or a pi that did not run under babysit).
		writeRoot(`${name}-here`, { kind: "process", parent: "pi-a", babysitId: job }, "pi-a");
		writeRoot(`${name}-own`, { kind: "process", owner: "self", babysitId: job });
		writeRoot(`${name}-old`, { kind: "process", namespace: `pi/${name}-old`, babysitId: job });
		writeRoot(`${name}-ref`, { kind: "subagent", parent: "pi-b", babysitId: job }, "pi-a");
		writeRoot(`${name}-top`, { kind: "subagent", parent: null, babysitId: job }, "pi-a");
		writeRoot(`${name}-outside`, { kind: "process", parent: null, babysitId: job });
		writeRoot(`${name}-foreign`, { kind: "subagent", owner: "foreign", babysitId: job });
		writeRoot(`${name}-user`, { kind: "subagent", owner: "user", babysitId: job });
		const started = spawnSync(binary, ["run", "-d", "--json", "--no-tty", "--id", job, "--", "sleep", "60"], { encoding: "utf8", env });
		expect(started.status, started.stderr).toBe(0);

		const live = gc();
		expect(live.skippedLive.sort()).toEqual([`${name}-here`, `${name}-old`, `${name}-own`]);
		expect(live.deleted.sort()).toEqual([`${name}-foreign`, `${name}-outside`, `${name}-ref`, `${name}-top`, `${name}-user`]);

		expect(spawnSync(binary, ["kill", "-s", job, "--json"], { encoding: "utf8", env }).status).toBe(0);
		const collected = gc();
		expect(collected.deleted.sort()).toEqual([`${name}-here`, `${name}-old`, `${name}-own`]);
		expect(readdirSync(rootBase)).toEqual([]);
	} finally {
		spawnSync(binary, ["kill", "-s", job, "--json"], { env });
		rmSync(rootBase, { recursive: true, force: true });
	}
});

test("index.ts and gc.mjs name the same root session file", () => {
	expect(GC_ROOT_SESSION_FILE).toBe(ROOT_SESSION_FILE);
});

test("GC treats an unreadable babysit registry as live for roots with unresolved local sessions", () => {
	const rootBase = mkdtempSync(path.join(os.tmpdir(), "babysit-gc-broken-"));
	try {
		mkdirSync(path.join(rootBase, "old", "meta"), { recursive: true });
		writeFileSync(path.join(rootBase, "old", "meta", "job.json"), JSON.stringify({ kind: "process", owner: "self", babysitId: "job-1" }));
		mkdirSync(path.join(rootBase, "done", "meta"), { recursive: true });
		writeFileSync(path.join(rootBase, "done", "meta", "job.json"), JSON.stringify({ kind: "process", owner: "self", babysitId: "job-2", remoteTerminalState: "exited" }));
		const result = gcBabysitRoots({ rootBase, currentRoot: "none", olderThanMs: 0, dryRun: false, now: Date.now() + 1e9, babysitBin: "/nonexistent/babysit" });
		expect(result.skippedLive).toEqual(["old"]);
		expect(result.deleted).toEqual(["done"]);
		expect(readdirSync(rootBase)).toEqual(["old"]);
	} finally {
		rmSync(rootBase, { recursive: true, force: true });
	}
});

test("index.ts imports only gc.mjs exports that every release has, so /reload survives upgrades", () => {
	const source = readFileSync(path.join(import.meta.dir, "index.ts"), "utf8");
	const block = /import \{([^}]*)\} from "\.\/gc\.mjs";/.exec(source)?.[1] ?? "";
	const imported = block.split(",").map((name) => name.replace(/^\s*type\s+/, "").trim()).filter(Boolean)
		.filter((name) => !name.startsWith("BabysitGc"));
	expect([...imported].sort()).toEqual([...GC_MODULE_IMPORTS].sort());
	// pi-babysit 0.13.0 gc.mjs exports; never extend this list.
	const released = ["ACTIVE_LEASE_PREFIX", "AUTOMATIC_GC_INTERVAL_MS", "GC_LOCK_FILE", "GC_STAMP_FILE", "gcBabysitRoots", "isConfirmedTerminalState", "processIsAlive"];
	for (const name of GC_MODULE_IMPORTS) expect(released).toContain(name);
	expect(source.match(/from "\.\/gc\.mjs"/g)).toHaveLength(1);
});

test("every host's registry is observed with one events channel and no namespace filter", () => {
	expect(registryEventsArgs(LOCAL_HOST)).toEqual(["events", "--interval", "1s", "--recent", "1d"]);
	expect(registryEventsArgs("ts://box")).toEqual(["--host", "ts://box", "events", "--interval", "1s", "--recent", "1d"]);
	expect(hostLabel(LOCAL_HOST)).toBe("this machine");
	expect(hostLabel("user@box")).toBe("user@box");
});

test("a session the stream leaves out is looked up before it counts as removed", async () => {
	const answer = (stdout: string, code = 0, stderr = "") => async (args: string[]) => {
		expect(args).toEqual(["status", "-s", "job-1", "--json"]);
		return { stdout, stderr, code };
	};
	const row = JSON.stringify({ session: "job-1", status: { state: "exited", exit_code: 3, alive: false } });
	expect(await lookUpSession("job-1", answer(row))).toMatchObject({ session: { id: "job-1", state: "exited", exit_code: 3 } });
	// Removed, or only another id starts with it.
	expect(await lookUpSession("job-1", answer("", 1, "Error: no session matching `job-1`"))).toEqual({ session: null });
	expect(await lookUpSession("job-1", answer(row.replace("job-1", "job-12")))).toEqual({ session: null });
	// Unknown, never reported as gone.
	expect(await lookUpSession("job-1", answer("", 1, "tailnet: timed out"))).toEqual({ error: "tailnet: timed out" });
	expect(await lookUpSession("job-1", answer("nonsense"))).toHaveProperty("error");
});
