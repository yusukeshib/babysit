# Claude Code plugin

The babysit plugin for [Claude Code](https://docs.claude.com/en/docs/claude-code)
(in [`claude/`](../claude/README.md)) gives Claude Code the tools that
pi-babysit gives pi: `babysit_run`, `babysit_check`, `babysit_send`,
`babysit_wait` and `babysit_kill`, with pi-babysit's parameters and semantics.
It is its own implementation for Claude Code; it does not use pi-babysit's
code. Its agents (`profile: "subagent"`) are Claude Code itself, run directly
by `babysit run`, with parent links, sender lines, latest answers, budgets, the
time warning and idle reap enforced inside each agent, busy/idle activity, exit
notifications that wake the session, a usage ledger and quit cleanup.

## Install

A host needs only `claude` (logged in) and babysit. Its MCP server and
hooks are hidden subcommands of the babysit binary (`babysit claude mcp`,
`babysit claude hook <Event>`, `babysit claude reap`, `babysit claude
widget`); its one code file, the session band's hooks module, runs inside
Claude Code itself, so no Node.js or other runtime is needed. Claude Code runs them as
`babysit`, looked up on the `PATH` Claude Code itself runs with (the same
way pi-babysit finds `babysit`): install babysit into a directory on that
`PATH`. When `babysit` is missing there, the plugin's MCP server fails to
start and its hooks report `babysit: command not found`.

```sh
babysit plugin install claude
```

writes the plugin to `~/.babysit/claude/` (each file atomically; files no
longer shipped are removed). That directory is also a one-plugin marketplace
named `babysit`; install registers it with
`claude plugin marketplace add ~/.babysit/claude` and
`claude plugin install babysit@babysit` (user scope), or updates both when
they are already there. Without `claude` on `PATH` it writes the files and
prints those commands. If Claude Code already has a different marketplace
named `babysit`, install stops and says so.

- `babysit plugin path claude` prints the directory.
- `babysit plugin uninstall claude` uninstalls the plugin, removes the
  marketplace and deletes the files.
- `babysit plugin list` shows each plugin (pi and claude): installed or not,
  version and directory.
- `babysit upgrade` runs `babysit plugin install claude` with the new binary
  when `~/.babysit/claude` exists. Claude Code copies an installed plugin into
  its own cache, so rewriting the files alone (`--files-only`) is not enough;
  running Claude Code sessions keep the old plugin until restarted.

"Plugin" is babysit's umbrella term for its agent integrations; pi calls its
kind an extension (see [pi.md](pi.md)).

For development, `claude --plugin-dir <checkout>/claude` loads the plugin
from a checkout without installing it; put the babysit you built first on
`PATH` (for example `PATH=$PWD/target/debug:$PATH claude --plugin-dir
$PWD/claude`), since that binary runs the MCP server and hooks.

To run agents on another host, that host needs `claude` installed and logged
in, and the plugin installed there (`babysit plugin install claude`).

## How it works

**Agents.** A Claude agent session is `claude` itself, started by babysit
with no wrapper:

```
babysit run -d --no-tty [--host H] [--no-parent] --env BABYSIT_SUBAGENT=1 --env <limits> \
  --timeout T -- claude -p --input-format stream-json --output-format stream-json \
  --verbose --replay-user-messages --permission-mode bypassPermissions \
  --disallowedTools Bash \
  [--model M] [--tools T] --append-system-prompt <agent guidance>
```

babysit-app recognizes such a session from its command line and shows and
controls it. babysit records the starter's session (`$BABYSIT_SESSION_ID`) as
its parent, also across hosts. A task or steering message is one stream-json
user line written with `babysit send`; it starts with the sender line. The
agent's answer is the `result` line in its log, read with bounded
`babysit log --raw --json --since` reads. `--replay-user-messages` makes
Claude echo each message it accepts (`isReplay: true`): that marks a task's
start, tells a busy agent from an idle one, and carries the sender line for
`latest`. A message written while a turn runs joins it (steering). The
interrupt (`babysit_send { keys: ["Esc"] }`) is the stream-json control request
`{"type":"control_request","request":{"subtype":"interrupt"}}`; the run ends
with a `result` of subtype `error_during_execution` and the task counts as
interrupted. `BABYSIT_CLAUDE_PERMISSION_MODE` overrides the permission mode.

A run that ends right after starting a background process (its `babysit_run`
result says `Process started (id: X). [notify-on-exit]` and no later wait or
kill collected X) is parked: the exit notification wakes the agent and the
woken run continues the same task (pi-babysit's parked-turn rule).

At start the agent must take its task and list the babysit plugin among its
MCP servers (its `system/init` line). An agent whose Claude Code lacks the
plugin could not enforce its limits, so it is killed and the start fails with
the install instruction; so does an agent whose session ends first (for
example `claude` missing on a remote host). A local agent of a plugin loaded
with `--plugin-dir` gets the same `--plugin-dir`.

**MCP server** (`babysit claude mcp`, one per Claude Code process; a
newline-delimited JSON-RPC server on stdio). It holds
the tools and a poller (every 1.5 s) that queues a notification when a
process this session started ends (grouped by `notificationGroup`), or when
an agent's owed task settles or the agent ends. Every report is claimed once,
so a result a wait collected is not notified again.

**Hooks** (`babysit claude hook <Event>`, wired in `hooks/hooks.json`), in every Claude that loads the
plugin:

- `PostToolUse` on the babysit tools, `asyncRewake`: the one notification
  waiter. It exits 2 with the notification on stderr, which wakes an idle
  Claude (interactive or headless); Claude shows it as `Stop hook blocking
  error from command "PostToolUse:..."`, so the text says it is not an error.
  A one-shot print session (`claude -p` with a prompt in any input format
  but stream-json) has no waiter: Claude Code runs `asyncRewake` hooks
  inline there (the tool result waits until the hook exits), and the
  session ends with its turn, so nothing could wake it. There the hook
  returns at once and every `babysit_run` waits inline, as pi does without
  a UI; `timeout: "none"` is refused for processes. The session is
  recognized by the Claude process's arguments.
- `Stop`: delivers pending notifications by continuing the turn
  (`decision: "block"`); else idle. It honors `babysit_kill { id: "self" }`.
- `UserPromptSubmit`: busy; pending notifications join the prompt.
- `SessionStart`, `UserPromptSubmit` and `Stop` report busy / idle with
  `babysit activity` when this Claude runs under babysit.
- `PreToolUse` on Bash: refuses every direct shell command, as pi's babysit
  extension does, with a reason that retries it as `babysit_run`; one that
  would start an interactive (TUI) `claude` or `pi`, or `babysit run ...
  claude|pi`, gets its own reason, and `babysit_run` applies that rule to
  its `command`.
- `SessionEnd`: the quit cleanup (bounded at 20 s), unless the reason is
  `clear`: processes this session started with `timeout: "none"`, and the
  sessions their commands started, are terminated. Agents are not.

In an agent (`BABYSIT_SUBAGENT=1`) the hooks also enforce its limits
(`AgentPreToolUse` and `AgentPostToolUse` exit at once in other sessions):

- Budget per task (`maxTurns`, `maxToolCalls`, `maxUsageTokens`, `maxCost`):
  a task starts with a message the agent takes while idle; steering and
  notification wakes belong to it. Tool calls are counted in PostToolUse;
  turns (model calls), tokens and cost come from the transcript
  (`transcript_path`), each assistant message once. At 80 % of a limit the
  agent is told to wrap up (`additionalContext`); at the limit it is told to
  stop calling tools and answer, and after the grace (90 s) its turn is
  stopped with `continue: false`.
- Time warning: at 80 % of the absolute timeout (measured from the Claude
  process's start) a running task is told once to finish; a task that
  starts later is told at its start unless its message carries the time note.
- Idle reap (`reapAfter`, default 120 s): `Stop` arms a detached timer
  process when no work the agent started is pending; `UserPromptSubmit`
  cancels it. When it fires, the agent runs the quit cleanup (bounded at
  20 s) and then its input is ended with `babysit send --eof` on its own
  session: Claude reads end-of-file on its stream-json stdin and exits 0,
  as a reaped pi agent does. SIGTERM is only a fallback, sent when the
  process is still alive 5 s after the end of input (or when the end of
  input could not be sent).
- Ending itself (`babysit_kill { id: "self" }`): an agent ends the same way
  once its reply is out (the Stop hook ends its input; a detached fallback
  sends SIGTERM 5 s later if it is still alive), and the SessionEnd hook
  runs the quit cleanup. An interactive Claude reads a terminal, not a
  pipe, so it is sent SIGTERM.

**State** (`~/.babysit/claude-state/state/<claude pid>-<start time>/`;
`BABYSIT_CLAUDE_STATE_DIR` overrides it): the sessions this Claude started or
addressed, pending notifications, one-time claims, the usage ledger, an
agent's task counters and its reap timer. The MCP server is a child of Claude
Code and the hooks run as its children, so both find the directory from the
Claude pid. The next MCP server removes directories of Claude processes that
are gone.

**Session band.** The hooks module `claude/hooks/register.tsx` (Claude Code's
function hooks) draws pi's session widget above the prompt: a header counting
the running sessions by kind, then one row per running session this Claude
started, its kind mark (`$` process, `@` agent) and description on the left,
its id, tailnet host and elapsed time on the right. In the terminal the id is
an OSC 8 link to `babysit://open?host=…&session=…`, which babysit-app opens;
the desktop app links only `https:` URLs, so there the id is plain text. A
terminal opens such a link its own way: Ghostty, for one, wants ⌘-click and
confirms a custom scheme first (since 1.4). The id is no `Button` running
`open` because a click in the band does not reach a Button there. The
terminal draws a rule above the band. The band is absent while nothing runs; Claude Code's own `[-]` collapses it. Every
3 s the module runs `babysit claude widget` with the session's hook
environment (`$CLAUDE_PID`), which reads the session's state directory, asks
each host's registry which of those sessions still run (no babysit call when
none was started), and prints the rows as JSON.

## Where it differs from pi-babysit, and why

- **Ending a turn.** An MCP tool cannot end Claude's turn. After a background
  start the result tells the model to end its turn; the PostToolUse waiter or
  the Stop hook delivers the notification. A one-shot `claude -p` session
  waits for every run inline instead.
- **Interrupting a foreground wait.** pi returns a foreground wait early when
  steering is queued. An MCP server cannot see queued messages; in an
  interactive Claude, Esc cancels the wait (the sessions keep running and are
  notified later). A message steering a Claude agent joins its turn after the
  running tool call returns.
- **Notification groups.** There is no automatic group (MCP calls carry no
  assistant message id); an explicit `notificationGroup` works.
- **Usage.** Claude has no API to add usage to its own totals, so the usage
  of agents is kept in a per-session ledger (pi-babysit's delta rule: the
  increase of the agent's cumulative totals at each settle) and reported in
  tool results and by `babysit_check` without an id. An agent's own ledger
  (its sub-agents) is not rolled up into its starter's.
- **Agent cost limit.** Claude reports exact cost only at a run's end. Inside
  a task, `maxCost` uses an estimate from the transcript's tokens at the
  model's rate learned from the agent's earlier results, or list prices per
  model family before its first result. The hard stop is applied at the next
  tool call or turn end after the grace, not by a timer.
- **Process lifecycle.** `lifecycle` and `retryOnWorkerDeath` are accepted
  and ignored: a cancelled foreground wait leaves the process running.
- **Agents.** Only Claude agents are started and messaged; pi agents appear in
  `scope: "agents"` for information. `tools` maps to `claude --tools`.
- **Abort.** `babysit_send { id, keys: ["Esc"] }` interrupts an agent's turn.
- **Sessions after a restart.** The sessions a Claude started are tracked per
  Claude process; a resumed conversation in a new process does not see them
  as its own (it can still address them by babysit id and host).
- **Quit cleanup.** It runs in the SessionEnd hook, because Claude Code stops
  its MCP servers first. `/clear` terminates nothing.

## Development

The runtime is Rust, in `src/claude/` (`mcp.rs`, `hook.rs`, `tools.rs`,
`stream.rs`, `limits.rs`, `guard.rs`, `state.rs`, `bs.rs`, `widget.rs`); the
tool schemas are `src/claude/tools.json`. `claude/` holds the plugin's
manifests, hook wiring, the session band's hooks module and its state types,
skill, README and license, embedded into the binary; `claude/tests/` holds
the module's tests, which are not installed.

```sh
cargo test --lib claude::   # stream parsing on recorded output (tests/fixtures/claude), hooks, limits, guard
cargo test --test claude    # the MCP server over stdio and the hooks, with real babysit sessions
cargo test --test plugin    # babysit plugin install|uninstall|path|list with a fake claude
claude plugin validate claude && claude plugin test claude   # the session band's hooks module
```
