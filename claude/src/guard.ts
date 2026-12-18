/**
 * The command guard (PreToolUse on Bash, and babysit_run's `command`): no
 * command may start an interactive (TUI) claude or pi, nor an agent through
 * `babysit run ... claude|pi`. Agents start only through babysit_run's
 * subagent profile. One-shot (`claude -p`, `pi -p`, `pi --mode json|rpc`),
 * informational and management invocations are allowed.
 */
import * as path from "node:path";

/**
 * The simple commands of a shell command line, each as its words with quotes
 * removed. A heuristic, not a shell grammar: commands are split at `;`, `&`,
 * `|`, newlines, parentheses, braces, backticks and `$(`; comments and
 * redirection targets are dropped.
 */
export function simpleCommands(script: string): string[][] {
	const commands: string[][] = [];
	let words: string[] = [];
	let word = "";
	let inWord = false;
	let redirect = false;
	const endWord = () => {
		if (inWord) {
			if (redirect) redirect = false;
			else words.push(word);
		}
		word = "";
		inWord = false;
	};
	const endCommand = () => {
		endWord();
		redirect = false;
		if (words.length > 0) commands.push(words);
		words = [];
	};
	for (let i = 0; i < script.length; i++) {
		const c = script[i];
		if (c === "\\") {
			if (script[i + 1] === "\n") i++;
			else if (i + 1 < script.length) {
				word += script[++i];
				inWord = true;
			}
		} else if (c === "'") {
			const end = script.indexOf("'", i + 1);
			const stop = end < 0 ? script.length : end;
			word += script.slice(i + 1, stop);
			inWord = true;
			i = stop;
		} else if (c === '"') {
			let j = i + 1;
			for (; j < script.length && script[j] !== '"'; j++) {
				if (script[j] === "\\" && '"\\$`'.includes(script[j + 1] ?? "")) j++;
				word += script[j];
			}
			inWord = true;
			i = j;
		} else if (c === "#" && !inWord) {
			const newline = script.indexOf("\n", i);
			i = newline < 0 ? script.length : newline - 1;
		} else if (c === " " || c === "\t") {
			endWord();
		} else if (";&|\n(){}`".includes(c) || (c === "$" && script[i + 1] === "(")) {
			if (c === "$") i++;
			endCommand();
		} else if (c === "<" || c === ">") {
			if (/^\d+$/.test(word)) {
				word = "";
				inWord = false;
			}
			endWord();
			while (script[i + 1] === ">" || script[i + 1] === "<") i++;
			if (script[i + 1] === "&") {
				i++;
				while (/[\d-]/.test(script[i + 1] ?? "")) i++;
			} else redirect = true;
		} else {
			word += c;
			inWord = true;
		}
	}
	endCommand();
	return commands;
}

const SHELLS = new Set(["sh", "bash", "zsh", "dash", "ksh", "fish"]);
const WRAPPERS = new Set(["env", "exec", "command", "builtin", "nohup", "setsid", "time", "nice", "sudo", "timeout", "stdbuf", "caffeinate"]);

/** A simple command's words without leading assignments and wrappers (`FOO=1 env timeout 5 claude`). */
export function commandWords(words: string[]): string[] {
	let i = 0;
	while (i < words.length) {
		if (/^[A-Za-z_][A-Za-z0-9_]*=/.test(words[i])) {
			i++;
			continue;
		}
		const base = path.basename(words[i]);
		if (!WRAPPERS.has(base)) break;
		i++;
		while (i < words.length && (words[i].startsWith("-") || (base === "env" && words[i].includes("=")))) i++;
		if (base === "timeout" && i < words.length) i++;
	}
	return words.slice(i);
}

const CLAUDE_SUBCOMMANDS = new Set(["mcp", "plugin", "plugins", "config", "doctor", "update", "upgrade", "install", "migrate-installer", "setup-token", "auth", "agents"]);
const CLAUDE_INFO_FLAGS = new Set(["-v", "--version", "-h", "--help"]);
const CLAUDE_VALUE_OPTIONS = new Set([
	"--model", "--permission-mode", "--plugin-dir", "--append-system-prompt", "--system-prompt", "--allowedTools", "--allowed-tools",
	"--disallowedTools", "--disallowed-tools", "--tools", "--add-dir", "--mcp-config", "--settings", "--session-id", "--resume", "-r",
	"--output-format", "--input-format", "--agents", "--fallback-model", "--setting-sources", "--max-budget-usd", "--effort", "--name", "-n",
]);

/** Whether `claude <args>` cannot open Claude's interactive UI. */
export function claudeInvocationAllowed(args: string[]): boolean {
	for (let i = 0; i < args.length; i++) {
		const arg = args[i];
		if (arg === "-p" || arg === "--print" || CLAUDE_INFO_FLAGS.has(arg)) return true;
		if (arg === "--") return false;
		if (CLAUDE_VALUE_OPTIONS.has(arg)) {
			i++;
			continue;
		}
		if (arg.startsWith("-")) continue;
		return CLAUDE_SUBCOMMANDS.has(arg);
	}
	return false;
}

const PI_VALUE_OPTIONS = new Set([
	"--provider", "--model", "--api-key", "--thinking", "--models", "--session", "--session-id", "--fork", "--session-dir", "--agent-dir",
	"-n", "--name", "-t", "--tools", "-xt", "--exclude-tools", "-e", "--extension", "--skill", "--prompt-template", "--theme", "--use-theme",
	"--system-prompt", "--append-system-prompt", "--tui-mode",
]);
const PI_INFO_FLAGS = new Set(["-h", "--help", "-v", "--version", "--list-models", "--export"]);
const PI_SUBCOMMANDS = new Set(["install", "remove", "uninstall", "update", "list", "config", "auth", "mcp"]);

/** Whether `pi <args>` cannot open pi's interactive UI. */
export function piInvocationAllowed(args: string[]): boolean {
	let first = true;
	for (let i = 0; i < args.length; i++) {
		const arg = args[i];
		if (arg === "--") break;
		if (arg === "-p" || arg === "--print" || PI_INFO_FLAGS.has(arg)) return true;
		if (arg === "--mode") {
			if (args[i + 1] === "rpc" || args[i + 1] === "json") return true;
			i++;
			continue;
		}
		if (arg === "--mode=rpc" || arg === "--mode=json") return true;
		if (arg.startsWith("-")) {
			if (PI_VALUE_OPTIONS.has(arg)) i++;
			continue;
		}
		if (first && PI_SUBCOMMANDS.has(arg)) return true;
		first = false;
	}
	return false;
}

type Use = { kind: "tui" | "babysit-run"; agent: "claude" | "pi" } | null;
const isAgentWord = (word: string) => ["claude", "pi"].includes(path.basename(word));

function wordsUse(words: string[], depth: number): Use {
	if (words.length === 0 || depth > 4) return null;
	const base = path.basename(words[0]);
	if (base === "claude") return claudeInvocationAllowed(words.slice(1)) ? null : { kind: "tui", agent: "claude" };
	if (base === "pi") return piInvocationAllowed(words.slice(1)) ? null : { kind: "tui", agent: "pi" };
	if (SHELLS.has(base)) {
		const flag = words.findIndex((word, index) => index > 0 && /^-[A-Za-z]*c[A-Za-z]*$/.test(word));
		return flag > 0 && words[flag + 1] !== undefined ? scriptUse(words[flag + 1], depth + 1) : null;
	}
	if (base === "babysit") {
		let i = 1;
		while (i < words.length && words[i].startsWith("-")) i += words[i] === "--host" || words[i] === "--dir" ? 2 : 1;
		if (words[i] !== "run") return null;
		const rest = words.slice(i + 1);
		const named = rest.find(isAgentWord);
		if (named) return { kind: "babysit-run", agent: path.basename(named) as "claude" | "pi" };
		const separator = rest.indexOf("--");
		const start = separator >= 0 ? separator + 1 : rest.findIndex((word) => !word.startsWith("-"));
		const inner = start >= 0 ? wordsUse(commandWords(rest.slice(start)), depth + 1) : null;
		return inner ? { kind: "babysit-run", agent: inner.agent } : null;
	}
	return null;
}

function scriptUse(script: string, depth: number): Use {
	let found: Use = null;
	for (const raw of simpleCommands(script)) {
		const use = wordsUse(commandWords(raw), depth);
		if (use?.kind === "babysit-run") return use;
		found ??= use;
	}
	return found;
}

/** Why `command` is refused, or null when it may run. */
export function tuiAgentViolation(command: string): string | null {
	const use = scriptUse(command, 0);
	if (!use) return null;
	if (use.kind === "babysit-run") {
		return `Do not start ${use.agent} with \`babysit run\` inside a command: start agents with babysit_run { description, profile: "subagent", task } so they are tracked, bounded and notified.`;
	}
	return use.agent === "claude"
		? "This command would start an interactive (TUI) claude, which no tool may do. Use `claude -p` for a one-shot answer, or start an agent with babysit_run { description, profile: \"subagent\", task }."
		: "This command would start an interactive (TUI) pi, which no tool may do. Run pi one-shot with `--print`/`-p` or `--mode json`, or start a Claude agent with babysit_run { description, profile: \"subagent\", task }.";
}
