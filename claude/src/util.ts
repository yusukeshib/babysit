/** Small helpers shared by the MCP server and the hooks. */

const DURATION_UNIT_MS = { ms: 1, s: 1_000, m: 60_000, h: 3_600_000, d: 86_400_000 } as const;
export type DurationUnit = keyof typeof DURATION_UNIT_MS;

/** A duration in babysit's grammar (`500ms`, `30s`, `10m`, `2h`, `1d`; a bare number is seconds). */
export function parseDuration(value: string | undefined): { amount: number; unit: DurationUnit; ms: number } | null {
	const match = /^\s*(\d+(?:\.\d+)?)\s*(ms|s|m|h|d)?\s*$/i.exec(value ?? "");
	if (!match) return null;
	const amount = Number(match[1]);
	const unit = (match[2]?.toLowerCase() ?? "s") as DurationUnit;
	if (!Number.isFinite(amount)) return null;
	return { amount, unit, ms: Math.round(amount * DURATION_UNIT_MS[unit]) };
}

export function parseDurationMs(value: string | undefined): number | null {
	return parseDuration(value)?.ms ?? null;
}

/** An idle grace in ms, or null when reaping is disabled (none/off/0 or invalid). */
export function reapGraceMs(value: string | undefined): number | null {
	if (value === undefined) return null;
	if (["none", "off"].includes(value.trim().toLowerCase())) return null;
	const ms = parseDurationMs(value);
	return ms === null || ms === 0 ? null : ms;
}

export function fmtDuration(ms: number): string {
	const total = Math.max(0, Math.round(ms / 1000));
	const h = Math.floor(total / 3600);
	const m = Math.floor((total % 3600) / 60);
	const s = total % 60;
	if (h > 0) return `${h}h${String(m).padStart(2, "0")}m`;
	if (m > 0) return `${m}m${String(s).padStart(2, "0")}s`;
	return `${s}s`;
}

export function isoSeconds(ms: number): string {
	return new Date(ms).toISOString().replace(/\.\d{3}Z$/, "Z");
}

/** Shell-quote one word for display. */
export function shq(word: string): string {
	return /^[A-Za-z0-9_@%+=:,./-]+$/.test(word) ? word : `'${word.replace(/'/g, `'\\''`)}'`;
}

/** `text` cut to `maxBytes` (UTF-8): its head and its tail with a marker between. */
export function clip(text: string, maxBytes = 8_000): string {
	const buf = Buffer.from(text, "utf8");
	if (buf.length <= maxBytes) return text;
	const marker = `\n… [${buf.length - maxBytes} bytes clipped] …\n`;
	const available = Math.max(0, maxBytes - Buffer.byteLength(marker));
	const headBytes = Math.floor(available * 0.3);
	const tailBytes = available - headBytes;
	const head = buf.subarray(0, headBytes).toString("utf8").replace(/\uFFFD+$/, "");
	const tail = buf.subarray(buf.length - tailBytes).toString("utf8").replace(/^\uFFFD+/, "");
	return `${head}${marker}${tail}`;
}

/** One line for display: control characters escaped, cut to `max` characters. */
export function oneLine(text: string, max = 120): string {
	const flat = text.replace(/\r?\n/g, "\\n").replace(/[\u0000-\u001f\u007f]/g, " ");
	return flat.length > max ? `${flat.slice(0, max - 1)}…` : flat;
}

export const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

/** Sleep `ms` unless `signal` aborts first; true when it aborted. */
export function sleepUnlessAborted(ms: number, signal?: AbortSignal): Promise<boolean> {
	return new Promise((resolve) => {
		if (signal?.aborted) return resolve(true);
		const onAbort = () => {
			clearTimeout(timer);
			resolve(true);
		};
		const timer = setTimeout(() => {
			signal?.removeEventListener("abort", onAbort);
			resolve(false);
		}, ms);
		signal?.addEventListener("abort", onAbort, { once: true });
	});
}
