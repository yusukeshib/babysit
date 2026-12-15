import { expect, test } from "bun:test";
import installSelfReaper, { parseDuration, parseDurationMs, reapGraceMs } from "./self-reap.ts";
import { parseDurMs, resolveRunTimeout, subagentReuseHint, terminatedOnQuit } from "./index.ts";

test("one duration grammar matches babysit's, including days", () => {
	for (const [input, ms] of [
		["500ms", 500],
		["30", 30_000],
		["30s", 30_000],
		[" 10 M ", 600_000],
		["2h", 7_200_000],
		["2d", 172_800_000],
		["1D", 86_400_000],
		["0s", 0],
	] as const) {
		expect(parseDurationMs(input)).toBe(ms);
	}
	for (const input of ["", "1.5s", "-1s", "10minutes", "s", "9007199254740992h", undefined]) {
		expect(parseDurationMs(input)).toBeNull();
	}
	expect(parseDuration(" 2 D ")).toEqual({ amount: 2, unit: "d", ms: 172_800_000 });
});

test("a day timeout launches and is recorded as bounded", () => {
	// resolveRunTimeout accepted "2d" while the metadata parser did not, so the
	// launch was recorded as unbounded and killed on Pi quit.
	const timeout = resolveRunTimeout("2d", false, false);
	expect(timeout).toBe("2d");
	const timeoutMs = parseDurMs(timeout) ?? undefined;
	expect(timeoutMs).toBe(172_800_000);
	expect(terminatedOnQuit({ kind: "process", timeoutMs })).toBe(false);
	expect(parseDurMs("1d")).toBe(86_400_000);
	expect(parseDurMs("none")).toBeNull();
	expect(parseDurMs("0")).toBeNull();
});

test("a zero reapAfter disables idle reaping everywhere instead of exiting at once", () => {
	for (const disabled of ["0", "0s", "0ms", "00m", "off", "none", "OFF", "not-a-duration", undefined]) {
		expect(reapGraceMs(disabled)).toBeNull();
		expect(subagentReuseHint(disabled ?? "none")).toBe("Session remains available until its absolute timeout.");
	}
	expect(reapGraceMs("2d")).toBe(172_800_000);
	// No agent is terminated when Pi quits, reaping or not.
	for (const reapAfter of ["0s", "1d"]) {
		expect(terminatedOnQuit({ kind: "subagent", reapAfter, parent: "pi-self" } as never, "pi-self")).toBe(false);
	}

	const previous = process.env.PI_BABYSIT_REAP_AFTER;
	try {
		for (const [value, installs] of [["0s", false], ["0ms", false], ["2d", true]] as const) {
			process.env.PI_BABYSIT_REAP_AFTER = value;
			const hooks: string[] = [];
			installSelfReaper({ on: (name: string) => hooks.push(name) } as never);
			expect(hooks.length > 0).toBe(installs);
		}
	} finally {
		if (previous === undefined) delete process.env.PI_BABYSIT_REAP_AFTER;
		else process.env.PI_BABYSIT_REAP_AFTER = previous;
	}
});
