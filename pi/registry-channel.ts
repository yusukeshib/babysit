import { spawn } from "node:child_process";
import { createInterface } from "node:readline";

/** `babysit events` protocol version this client speaks. */
export const EVENTS_PROTOCOL = 1;
const CONNECT_TIMEOUT_MS = 30_000;
/** Limit of a `sync` barrier on a connected registry (self-reap.ts BEFORE_EXIT_BOUND_MS leaves room for it). */
export const SYNC_TIMEOUT_MS = 10_000;

/**
 * Client for `babysit [--host H] [--dir D] events`: a registry snapshot kept
 * current by change lines, with a `sync` barrier for read-your-writes queries.
 * The snapshot belongs to one connection; after a disconnect it is discarded
 * instead of served stale, and the caller reconnects with a new channel.
 */
export class RegistryChannel<T extends { id: string }> {
	private readonly child: ReturnType<typeof spawn>;
	private readonly entries = new Map<string, T>();
	private readonly pending = new Map<number, () => void>();
	private sequence = 0;
	private phase: "hello" | "snapshot" | "ready" | "closed" = "hello";
	private failure = "registry connection closed";
	private babysitVersion: string | undefined;

	constructor(command: string, args: string[], env: NodeJS.ProcessEnv) {
		// Own a process group so closing also stops any transport grandchild.
		const child = this.child = spawn(command, args, { env, stdio: "pipe", detached: process.platform !== "win32" });
		// A background observer must never keep the host process alive.
		child.unref();
		for (const stream of [child.stdin, child.stdout, child.stderr]) (stream as unknown as { unref?: () => void } | null)?.unref?.();
		let stderr = "";
		child.stderr!.on("data", (chunk) => { stderr = (stderr + chunk).slice(-2048); });
		child.on("error", (error) => this.close(error.message));
		child.stdin!.on("error", (error) => this.close(error.message));
		child.on("close", (code, signal) => this.close(stderr.trim() || `registry stream exited (${signal ?? code})`));
		createInterface({ input: child.stdout! }).on("line", (line) => {
			try {
				this.receive(JSON.parse(line));
			} catch (error) {
				this.close(`invalid registry stream: ${error instanceof Error ? error.message : String(error)}`);
			}
		});
	}

	get closed(): boolean {
		return this.phase === "closed";
	}

	/** The babysit version the host announced in its hello; undefined before it, or from versions that did not send one. */
	get version(): string | undefined {
		return this.babysitVersion;
	}

	close(reason = "registry connection closed"): void {
		if (this.closed) return;
		this.phase = "closed";
		this.failure = reason;
		this.entries.clear();
		this.child.stdin?.destroy();
		if (this.child.pid !== undefined && this.child.exitCode === null && this.child.signalCode === null) {
			try {
				if (process.platform === "win32") this.child.kill();
				else process.kill(-this.child.pid, "SIGTERM");
			} catch {
				// Already exited.
			}
		}
		for (const finish of [...this.pending.values()]) finish();
	}

	/** Latest pushed registry contents without a round trip; undefined until ready. */
	snapshot(): T[] | undefined {
		return this.phase === "ready" ? [...this.entries.values()] : undefined;
	}

	/** Registry contents after a barrier issued now, or the connection error. */
	async sync(): Promise<{ sessions: T[]; error?: string }> {
		if (!this.closed) {
			const sync = ++this.sequence;
			const timeoutMs = this.phase === "ready" ? SYNC_TIMEOUT_MS : CONNECT_TIMEOUT_MS;
			await new Promise<void>((resolve) => {
				const timer = setTimeout(() => this.close(`registry did not answer within ${timeoutMs / 1000}s`), timeoutMs);
				this.pending.set(sync, () => {
					clearTimeout(timer);
					this.pending.delete(sync);
					resolve();
				});
				this.child.stdin!.write(`${JSON.stringify({ sync })}\n`);
			});
		}
		return this.phase === "ready" ? { sessions: [...this.entries.values()] } : { sessions: [], error: this.failure };
	}

	private receive(event: { type?: unknown; protocol?: unknown; version?: unknown; sessions?: T[]; session?: T; id?: unknown; sync?: unknown; message?: unknown }): void {
		if (this.closed) return;
		if (event.type === "error") throw new Error(String(event.message ?? "unspecified error"));
		if (this.phase === "hello" && event.type === "hello") {
			if (event.protocol !== EVENTS_PROTOCOL) {
				throw new Error(`babysit events protocol ${String(event.protocol)} is unsupported (expected ${EVENTS_PROTOCOL})`);
			}
			if (typeof event.version === "string") this.babysitVersion = event.version;
			this.phase = "snapshot";
			return;
		}
		if (this.phase === "snapshot" && event.type === "snapshot" && Array.isArray(event.sessions)) {
			for (const session of event.sessions) this.store(session);
			this.phase = "ready";
			return;
		}
		if (this.phase === "ready") {
			if (event.type === "changed" && event.session) return this.store(event.session);
			if (event.type === "removed" && typeof event.id === "string") {
				this.entries.delete(event.id);
				return;
			}
			if (event.type === "synced" && typeof event.sync === "number") {
				this.pending.get(event.sync)?.();
				return;
			}
		}
		throw new Error(`unexpected ${String(event.type)} event in ${this.phase} phase`);
	}

	private store(session: T): void {
		if (typeof session?.id !== "string") throw new Error("registry session has no id");
		this.entries.set(session.id, session);
	}
}
