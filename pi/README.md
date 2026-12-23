# pi-babysit

A [pi](https://github.com/earendil-works/pi) extension that runs **any shell
command** under [babysit](https://github.com/yusukeshib/babysit)-supervised
sessions — one context-safe substrate for quick commands, background processes,
and pi subagents.
It retires both `@mjakl/pi-processes` (the `process` tool) and the old
`pi-subagent` extension.

## Install

pi-babysit ships inside [`babysit`](https://github.com/yusukeshib/babysit)
and always has the same version as the binary. Install babysit (see its
README), then let it install the extension:

```sh
babysit plugin install pi
```

This writes the extension to `~/.babysit/pi/` and registers that directory
with pi (`pi install ~/.babysit/pi`). It also removes the old npm package
(`npm:@yusukeshib/pi-babysit`) from pi's settings, so the two copies never
load together. Without `pi` on `PATH` it writes the files and prints the
`pi install` command to run.

`babysit upgrade` refreshes the files after replacing the binary. Remove it
with `babysit plugin uninstall pi`.

If `babysit` is missing or older than 0.16.0, every tool fails with upgrade
instructions.

pi-babysit is built for agents: pi runs as `pi --mode rpc` (for example under
babysit-app), and the only human-facing surfaces are the session widget,
the one-line tool rows, notifications and the session links in tool results.
It registers no slash commands; pi renders its messages with the default
renderers.

## The model

Every session is a babysit worker recording all output to a log, reachable
from anywhere. Workers live in each host's babysit registry (`~/.babysit`)
without a babysit namespace; pi-babysit's own metadata lives in
`~/.pi-babysit/<pi-session-id>/` and names the sessions this pi session
tracks. Two kinds:

| kind | started by | completion | on completion |
| ---- | ---------- | ---------- | ------------- |
| **process** | `babysit_run { description, command }` | process **exit** | automatic notification message (`triggerTurn`), batched for all exits observed in the same poll — the agent may end its turn after starting and is resumed on exit, same contract as the old `process` tool |
| **agent** (`profile: "subagent"`) | `babysit_run { description, profile: "subagent", task, noParent? }` | `agent_settled` in the RPC event stream (the agent remains reusable during its idle grace) | `foreground: true` returns the answer in the same tool call; for a background agent the starter is told when it settles, and reading its answer with `babysit_wait` is optional. Its usage is rolled up into the starter's session |

### Agents, parent and host

There is one kind of agent. Every agent is an independent pi agent session:
it enforces its own limits, it is never terminated because another agent or
pi ended, and anyone may message it (the agent that started it, other agents,
a human in babysit-app). The agent that starts it only differs in being the
first to talk to it.

babysit records as a session's `parent` the session it was started from (the
inherited `$BABYSIT_SESSION_ID`, which babysit forwards to remote hosts too),
so every agent or process started by an agent records that agent as its
parent, and babysit-app shows it under that agent. `noParent: true` passes
`babysit run --no-parent`: the agent has no parent and babysit-app shows it
top-level. It changes nothing else. Host is an orthogonal attribute: an agent
can run on any tailnet host.

An agent can run `babysit parent -s CHILD NEW_PARENT` with `babysit_run`
to change the registry link without interrupting the child. Use babysit ids
on the same host. The new parent's ancestors must also be available there.
This does not move tasks between Pi sessions. The new
parent can read the answer with `babysit_wait { description, id: CHILD, latest: true }`.

A session is **started here** when the parent Pi recorded at launch is this
pi's own babysit session. Everything else this pi tracks is a
**reference** it messages, reads or kills explicitly: an agent started with
`noParent`, a session addressed by host and babysit id (another pi's agent or
child, a manual session), one started by an earlier babysit session of this
pi session, and metadata from older versions (which recorded an `owner` or a
babysit namespace instead of a parent). Being started here decides only two
things: the [usage roll-up](#usage-roll-up) and the
[process quit policy](#process-ownership-interruption-shutdown-and-reload).
No agent's lifetime depends on it.

A pi that does not itself run under babysit has no `BABYSIT_SESSION_ID`: what
it starts has no parent, nothing counts as started there, and babysit-app
shows its agents as top-level agents.

Every agent gets the same defaults: a 15m absolute `timeout` and a 120s idle
reap (`reapAfter`). Any agent may be given another `timeout`, `reapAfter` or
a task budget; a long-lived agent such as a team lead is started with
`timeout: "none"` and `reapAfter: "none"`, and is then the user's to stop
(babysit-app shows it). Every agent gets the same system prompt: it is an
independent agent; its first message says who asked; it finishes each task
with a final answer, which that agent reads; a human may message it through
babysit-app, and their instructions win; it may message or start other
agents; it never starts an interactive pi. Agents may start agents of their
own: there is no depth limit.

Every agent session is `pi --mode rpc`. Starting an interactive (TUI) pi is
forbidden: `babysit_run { command }` rejects a command that runs `pi` without
`--mode rpc`, `--mode json`, `-p` or `--print`, unless it is informational or
management (`--help`, `--version`, `--list-models`, `--export`, `install`,
`remove`, `uninstall`, `update`, `list`, `config`, `auth`, `mcp`), and rejects
`babysit run … pi …` inside a command: agents start only through
`babysit_run { profile: "subagent", task, host }`.

The **profile is a tool parameter, not a separate tool set**: domain knowledge
(RPC bookkeeping, per-task byte offsets, parked-turn detection, inline
message delivery, spawn validation) lives in code, while the LLM sees one small
generic surface.

Because process sessions are real PTYs (unless `pty: false`), the agent can also **drive interactive
programs** (installers, wizards, REPLs): type with `babysit_send`
(text or named keys) and read the rendered screen with
`babysit_check { description, screen: true }` — a capability neither retired extension had.

## Tools (LLM-callable)

All five tools require a short, non-blank `description` explaining the purpose
of that call.

| Tool | What it does |
| ---- | ------------ |
| `babysit_run` | Run any command (`description` + `command`, optional `name`/`pty`/`timeout`/`idleTimeout`/`retryOnWorkerDeath`/`notificationGroup`/`lifecycle`/`host`). Set `foreground: true` for one process or subagent whose result is needed in the same tool call; use `returnPattern`/`returnLines`/`maxBytes` to keep noisy process output bounded. Foreground and non-interactive process waits default to lifecycle `attached`, which terminates the process tree if that owning tool call is interrupted; background starts default to `detached`. Or start an agent (`description`, `profile: "subagent"`, `task`, optional `host`/`name`/`model`/`tools`/`timeout`/`reapAfter`/budget fields/`noParent`): it records this pi as its parent unless `noParent: true`, and its answer is optional to read with `babysit_wait`. Subagent `continueAfterStart: true` is accepted as a compatibility alias for the default background behavior. Quick commands return inline; longer process runs notify in the background |
| `babysit_check` | Without an id, list this pi session's sessions with state/kind filters; `scope: "agents"` lists running pi agent sessions on every tailnet host instead, and `scope: "hosts"` lists this machine and every babysit host with its label, description and current usage. With an id (and optional `host`), inspect bounded output, search with `pattern`, or capture a TUI with `screen: true`; an agent shows the progress of this pi's task with it and the [latest answer](#an-agents-latest-answer) of its most recent settled task, whoever asked; `maxBytes` overrides the 4 KB default up to 24 KB |
| `babysit_send` | Process: type `text` / press `keys` into the PTY. Agent: every message starts with your sender line. An agent started here: steer mid-run, or send a follow-up task when confirmed settled (`mode: auto/steer/task`); `auto` resumes an interrupted (aborted) task with a prompt that continues it; explicit task mode rejects busy, parked, interrupted, or unknown state. Any other agent (optional `host`): a prompt when it is idle or steering while it streams |
| `babysit_wait` | Block until done: process exit (or `expect: "regex"` readiness marker, processes only), agent task completion or answer; `latest: true` (agents only) returns an agent's [latest answer](#an-agents-latest-answer), whoever asked. `timeout` is a duration (`"0s"` checks once without waiting); omitted or `"none"` waits indefinitely. Multi-wait: up to 32 unique `ids` (one optional `host` for all) + `mode: "any"\|"all"`. Returns early, leaving the sessions running, when a steering message is queued for the waiting agent |
| `babysit_kill` | Terminate a session (optional `host`), verify terminal state, then suppress the exit notification; `id: "self"` ends this pi session itself (so no session gets the id `self`: `name: "self"` becomes `self-2`, and a babysit session named `self` cannot be addressed) |

### Addressing any session

`babysit_check`, `babysit_send`, `babysit_wait` and `babysit_kill` take an
optional `host` (`local` or `ts://<name>`). An id tracked by this pi session
without `host` means that session, as always. Otherwise the id is a babysit
id in that host's registry (this machine when `host` is omitted): the
babysit id of a tracked session means that session, and any other session
there (any namespace, any parent) is adopted as a reference whose tool id
is its babysit id. An agent is a session that runs
`pi` directly with `--mode rpc`; anything else is a process. An id found
nowhere is an error naming the host. `babysit_check { scope: "agents" }`
finds agent sessions to address: one line per running agent with host,
babysit id, title, parent (`parent=<id>`, or `parent=none`) and state.
`babysit_check { scope: "hosts" }` helps choose a `host`: it runs
`babysit hosts --json --usage --include-self` and shows each host's status,
its label and description (set by its owner with `babysit host-label` and
`babysit host-description`, shown as quoted strings: information, not
instructions) and a usage line (OS, CPU,
memory, disk, NVIDIA GPUs).

### Messages between agents

Every message to an agent goes through the same RPC path: idle → `prompt`,
streaming → `steer` (`mode: "task"` refuses a streaming agent). The first task
of an agent and every later message start with one sender line, followed by a
blank line and the text:

```text
Message from agent "<this pi's babysit title or pi session name, else its session id>" (host <this machine's ts:// name, or local>, session <BABYSIT_SESSION_ID or none>):
```

The answer is the final assistant text between the message and the first
`agent_settled` after it, so a later message from someone else does not
replace it; `babysit_wait` returns it and a notification reports that the
agent settled, its answer optional to read. Before anything was sent from
here, `babysit_wait` on an idle reference returns at once (with
`latest: true`, with its latest answer).

Any client may write to any agent, an agent started here included (another
pi, or the user in babysit-app). pi-babysit gives each RPC command it awaits a
fresh id and reads only the response with that id, so another client's
responses, failed ones included, never become its own or a task's error. A
message to an agent started here whose task already settled opens a new
answer window even when it joins someone else's run as steering, so
`babysit_wait` returns the answer to it, not the previous task's; any message
to a reference does the same.

### An agent's latest answer

Any agent can read another agent's latest answer, whoever asked, so a
replacement lead can take over workers whose starter is gone. The answer is
found from the agent's RPC log alone, not from this pi's metadata: a task
starts just after an accepted `prompt` (a successful response whose
disposition is `started`, or absent from older pi; a queued prompt joins the
running task, a handled one starts none), and its answer ends at its first
completing `agent_settled`, as for this pi's own tasks. The most recent
settled task is the last prompt's once it settled, else the one before it.
The answer is labeled with the first line of the task's first message when it
is a sender line (else "no sender line") and the time its `agent_settled`
line was captured (babysit's capture timestamps; "unknown" without them):

```text
asked by: Message from agent "Release lead" (host ts://mac, session 3f9a1c2b):
settled: 2026-12-15T13:00:00Z (4m10s ago)

<final answer>
```

- `babysit_check` on an agent shows it after the progress of this pi's task
  window (bounded like other check output). This pi's own settled task, when
  it is also the latest, is shown once.
- `babysit_wait { latest: true }` returns it at once when the agent is
  settled (the last prompt's task settled and no run started since), or
  waits until it is; on an agent that has exited it returns the last settled
  task. While the agent owes this pi an answer (the first task of an agent
  started here, or a message sent from here, not yet collected), the wait is
  the usual one for that answer: someone else's task is never reported as the
  reply to this pi's own message. It collects nothing. Processes ignore it.

The log is scanned incrementally with `babysit log --skip-json`, which
replaces message streams, tool executions, turn and run ends and
`get_messages` responses by length markers, so only small lines are read;
each settled task is parsed once.

The built-in `bash` tool is removed from the active tool set so the model does
not waste a failed tool turn before choosing `babysit_run`. Process commands
retain the built-in Bash tool's dynamic Pi metadata environment:
`PI_SESSION_ID`, `PI_SESSION_FILE`, `PI_PROVIDER`, `PI_MODEL`, and
`PI_REASONING_LEVEL`. A fallback `tool_call` hook still blocks direct shell
calls if another extension or preset re-enables `bash`, including shell
backgrounding (`… &`, `nohup`, `setsid`, `disown`).

## Describe every operation

Every babysit tool call requires a non-blank `description`. Explain the purpose
briefly in language the user can understand. For `babysit_run`, `name` remains
a stable session identifier, while `command` / `task` contains the execution
instructions. Its description is trimmed and saved with the session. For
`babysit_check`, `babysit_send`, `babysit_wait`, and `babysit_kill`, the description
explains only that operation and never overwrites the session description.
Descriptions are display metadata, not shell code, stdin, or instructions sent
to the subagent.

```text
babysit_run { description: "Run regression tests", command: "bun test", foreground: true, timeout: "10m" }
babysit_run { description: "Review the authentication changes", profile: "subagent", task: "Review the authentication diff for security regressions", maxTurns: 5 }
babysit_check { description: "Inspect build errors", id: "build", pattern: "ERROR" }
babysit_wait { description: "Wait for the build to finish", id: "build" }
babysit_send { description: "Ask the reviewer to check authorization too", id: "review", text: "Also check authorization." }
babysit_kill { description: "Stop the unused development server", id: "dev-server" }
```

To end the pi session itself (for example when the user asks it to stop),
the agent calls `babysit_kill` with `id: "self"`. pi shuts down gracefully once
the current reply is delivered (in RPC mode, when the run settles), which also
ends the babysit session it runs as. That session's id is read from
`BABYSIT_SESSION_ID` when the extension loads and named to the agent: the
commands `babysit_run` starts each get a session (and `BABYSIT_SESSION_ID`) of
their own, so the agent cannot find it in a command's environment. Its babysit
id works as well as `"self"`.

```text
babysit_kill { description: "End this session as the user asked", id: "self" }
```

Session lists, the session widget, tool rows, and completion notifications show the
session's original description. Older saved sessions without a description
fall back to their command or task. Callers must supply a description for
every call; blank or missing values are rejected before execution.

The `babysit_run` description also becomes the babysit session title, shown by
`babysit list` and nursery instead of the opaque id. It is set best effort with
`babysit title` right after a confirmed launch, on every host. An older babysit
without the `title` command simply gets no title; the launch is unaffected and
that host is not asked again until Pi restarts.

## Activity of a pi under babysit

A pi that runs as a babysit session (`$BABYSIT_SESSION_ID` is set: an agent
started by another agent, or a top-level agent started by babysit-app) reports
its own activity with `babysit activity`: `busy` at every `agent_start`, `idle`
at every `agent_settled` (also after an aborted run: pi then waits for input),
and `idle` at session start. `babysit list --json` and `babysit events` show it
as `activity` while the session is live, so babysit-app can mark the agents
that are working. The calls never block pi: they run one at a time in the
background, and only the latest state is written next. Failures are ignored;
an older babysit without the `activity` command is not asked again until Pi
restarts.

## One model for every host

Every session lives in the default babysit registry of its host (this machine
when `host` is omitted or `"local"`, otherwise a tailnet host `ts://<name>`),
without a babysit namespace. pi-babysit launches nothing with `--namespace`
and removes `BABYSIT_NAMESPACE` from the environment of every babysit
invocation, so neither its sessions nor anything their commands start inherit
a namespace (for example `pi-rpc` from a babysit-app agent). Every operation is the same babysit command,
`babysit [--host H] <command> -s ID`, so status, waits, logs, search, kill and
failure handling behave identically on every host. A registry is shared by
every Pi session and by manual `babysit` use, so a session's babysit id is its
Pi id plus a random suffix (for example `build-3f9a1c`); tools keep using the
Pi id.

- **Status** comes from one persistent `babysit [--host H] events` connection
  per host (no namespace filter), shared by every tracked session there, which
  pushes registry changes; explicit checks add a sync barrier on it. The background poller reads the pushed snapshot without
  spawning anything per tick.
- **Waits** use `babysit wait`. babysit records a terminal state only after the
  final output reached the log, so output read after an exit is complete.
- **Output** is read with `babysit log` (`--tail`, and `--grep` for `pattern`,
  which is a Rust regex). Results show an executable
  `babysit [--host …] log -s …` command as the log locator.
- **Launches** pass `--id`, `--cwd` and `--env` to `babysit run -d`. A
  session is tracked only after babysit confirmed its registration.

Agents use the same registries and commands, so `host` works for them too:

- **Launch** has one path for every agent:
  `babysit [--host H] run -d --no-tty --json --id ID [--no-parent] [--cwd] [--env …] --timeout T -- pi --mode rpc [args]`.
  With plain pipes (no PTY), tasks and steering messages of any length
  travel inline through `babysit send`, and babysit-app recognizes the
  session as a pi RPC agent. Every agent is marked with
  `PI_BABYSIT_SUBAGENT=1` (the host's own pi-babysit then installs the
  self-reaper and enforces the agent's limits, which arrive in the
  environment too) and inherits this pi's session as its parent, unless
  `noParent` adds `--no-parent`. The marker, idle grace and limits a pi was
  launched with are its own: babysit invocations drop them, so an agent or
  process it starts never inherits them.
- **Progress** comes from Pi's RPC event stream, read with
  `babysit log --raw --since N --json` once and then streamed by one resident
  `babysit log --raw --follow --since N` per running agent started here or
  owing this pi an answer, and for the length of a `babysit_wait` on any other
  agent; otherwise (a reference that is only inspected) an agent is read
  incrementally when a tool call asks, with no resident stream. Results show
  `babysit [--host …] log -s … --raw` as the log locator.
- **Responses** to the RPC commands pi-babysit sends (`get_state`, `prompt`,
  `steer`) are awaited with `babysit expect --json` and read from the front of
  the range, up to the offset `expect` reports, with streaming updates
  skipped (`--skip-json`), however much the agent writes after answering.

## Remote processes over the tailnet

Install `babysit` 0.37.0 or newer on both machines and run `babysit serve` on
each, logged in to the same tailnet (see babysit's
[docs/hosts.md](../docs/hosts.md)). A remote host is `ts://<name>`. Remote subagents also need `pi` on the host's
`PATH` (with its own model credentials) and babysit 0.43.0 or newer there,
whose pi-babysit enforces the agent's budget and time warning inside the
agent; pi-babysit refuses to start an agent on a host whose registry announces
an older babysit (`babysit upgrade` there also updates its pi-babysit). An
older remote babysit is reported as such.
pi-babysit does not install remote software or copy credentials.

```text
babysit_run { description: "Run tests on Linux", host: "ts://yusuke-t4", cwd: "/home/yusuke/project", command: "bun test", foreground: true, timeout: "10m", returnLines: 30 }
babysit_run { description: "Open a remote Python REPL", host: "ts://server", command: "python3 -i", name: "remote-repl", timeout: "none", continueAfterStart: true }
babysit_check { description: "Read the remote REPL screen", id: "remote-repl", screen: true }
babysit_send { description: "Evaluate a value in the remote REPL", id: "remote-repl", text: "print(42)" }
babysit_kill { description: "Close the remote REPL", id: "remote-repl" }
babysit_run { description: "Review the Linux build", host: "ts://yusuke-t4", cwd: "/home/yusuke/project", profile: "subagent", task: "Find why the build fails", foreground: true }
babysit_run { description: "Start a top-level agent", host: "ts://yusuke-t4", profile: "subagent", noParent: true, timeout: "none", reapAfter: "none", task: "Investigate the flaky deploy and report to the user" }
babysit_check { description: "Find agents on every host", scope: "agents" }
babysit_check { description: "Choose an idle GPU host", scope: "hosts" }
babysit_send { description: "Ask the release agent", host: "ts://mac", id: "3f9a1c2b", text: "Is the 0.38.0 release done?" }
babysit_wait { description: "Read the release agent's answer", host: "ts://mac", id: "3f9a1c2b", timeout: "10m" }
babysit_wait { description: "Take over a worker: read its latest answer", host: "ts://mac", id: "7c2e9d10", latest: true }
```

What differs between hosts are facts of the host, not code paths. `cwd`
defaults to Pi's cwd on this machine and to the login home on a remote host,
**never** the local checkout. Commands run in `$SHELL` here and POSIX `sh` on a
remote host. Pi metadata environment values are passed as `--env` arguments
(visible in process listings, so never pass secrets that way); the local
`PI_SESSION_FILE` path is not forwarded to remote hosts. A subagent runs `pi`
from the host's `PATH` with that host's Pi configuration.

Sessions this pi session does not track are never listed by the default
`babysit_check`, and are adopted (as references) only when
a tool call addresses them by id. Resume the same Pi session to reconnect.
Remote logs stay on the host and are never deleted by pi-babysit.

A registry connection failure (for example a network outage) is **unknown status**, not
process exit. Workers may survive disconnects. If the reply to a launch on a
remote host is lost (exit 255), the registry decides whether the worker exists; a
failed launch is reported with a `babysit … status` command for inspecting the
host, and nothing is persisted. A command babysit could not start (for example
a missing working directory) is reported as a failed launch with babysit's
error, on every host, and is not tracked. Attached foreground interruption
stops the transport immediately (the CLI runs in its own process group), then
explicitly kills the worker and claims cleanup only after terminal-state
confirmation; unreachable cleanup is reported as unverified. Detached waits do not own the worker. Pi quit attempts
cleanup of tracked workers that would never end on their own (see
[shutdown](#process-ownership-interruption-shutdown-and-reload)) and of
untracked work its own processes' commands started (found by the babysit
`parent` chain), reporting unverified cleanup to stderr. Local GC retains
roots with live local or unresolved remote sessions started there (each root
records the babysit session its pi last ran as); references never keep a
root.

Sessions recorded by pi-babysit 0.13 or older (metadata with no parent, owner
or babysit namespace) are ignored: they are not listed, polled, notified
or killed.

When a registry answers but does not list a tracked worker (for example a
record removed on the host), the session is resolved as `dead` with a "not in
the babysit registry" note: it sends one completion notification, leaves the
session widget, and its result becomes readable. A persisted terminal state (`exited`/`killed`,
with its exit code, or `dead`) is final, so a finished session never reappears
as running/unknown while its registry is unreachable. `babysit_kill` on a `dead`
session succeeds without a live worker to signal and suppresses its notification.

Launches record their absolute `timeout`, which babysit enforces on the worker
itself. When the registry cannot be reached and that timeout plus a 60s grace
has elapsed, the worker has necessarily stopped: the session resolves as `dead`
with a note that exit status and output are unavailable, notifies once, and
stops being polled. A later successful observation supersedes it. Sessions
started with `timeout: "none"` have no such bound.

The background poller only connects to registries that still have unsettled
tracked sessions. When a host's connection keeps failing, the poller re-dials it
at most once every 2.5s, with backoff (free for two consecutive failures, then
5s doubling up to 60s), and sleeps while such sessions are the only pending
work. Explicit `babysit_check`/`wait`/`kill` calls for a session always query
its registry; session lists, the session widget and quit cleanup report persisted
terminal states without contacting hosts that have nothing else running.

A status that cannot be read (the registry is unreachable, or its `babysit
events` stream ended, as it does after `babysit upgrade`) is unknown, never
"exited" or "missing". A `babysit_wait` on an agent keeps retrying it about
once a second until its `timeout`, then reports a timeout that names the
transport error (an interrupted wait names it too), and does not collect the
agent's answer, which is still delivered once it is read. A `babysit_wait` on
a process retries a few times and then returns as interrupted, naming the
error. `babysit_send` sends nothing and
`babysit_kill` reports the kill as unverified, naming the error.

## Session widget

A widget above the editor (key `pi-babysit`) lists the running sessions this
Pi session started, oldest first, including reusable idle agents, as
babysit-app lists a session's running children:

```text
▾ 2 agents, 1 process running
  @ Snow cracks PR 1: compile, measure V1                   dfg1b  46m
  @ R4 honey thread beading: cause investigation            honey  46m
  $ Run regression tests                      cargo-test  yusuke-t4  3m
```

The header counts the sessions by kind; a left click on it closes or opens
the list (open by default, kept until Pi restarts). Each row has the kind
mark (`@` agent, `$` process) and title (the recorded description, else the
command or task) on the left, truncated to fit with `…`; on the right the
session id the tools use, the host when it is not this machine, and how long
the session has run, to the minute (`<1m`, `12m`, `1h 05m`). Past 8 rows the
rest are counted on one `… N more` row. The widget changes only when a
session starts or ends or an elapsed minute passes; there is no timer of its
own.

Only the id is a link, to `babysit://open?host=<host>&session=<id>` (the
session's host and babysit id, both percent-encoded): clicking it opens the
session in an app that handles the `babysit` URL scheme (for example
babysit-app), on the machine running Pi. The links are emitted only when the
terminal supports hyperlinks. The widget is removed when no session is
running, and on reload or session switch.

## Tool rows

Each babysit tool call renders as one header line: the tool name and the
call's `description` on the left; on the right the sessions the call
concerns (their ids from `details.links`, below, ` · `-separated and linked
like the widget's) and its status, `running…` while it runs, then how long it
took (`408 ms`, `2.4s`, `1m 05s`). The description is cut before the ids
are. Collapsed, a call shows only this line (a failed call also the first
three lines of its result); expanded with Pi's tool expand key, the whole
result.

## Logs without context flooding

`babysit_run`, `babysit_wait`, and automatic completion notifications always
return lifecycle metadata and the `babysit … log -s …` command that prints the
complete output.
Explicit run/wait results inline complete output up to 8 KB; unsolicited
completion notifications use a stricter 2 KB per-process output cap and an 8 KB
aggregate message cap. Process exits observed in one poll share one message and
trigger one agent turn. If even the compact summaries and log paths exceed the
aggregate cap, the largest fitting prefix is delivered and the remainder stays
pending for the next poll. Larger output stays out of model context. Inspect it
through the session id without creating another shell session:

```text
babysit_check { description: "Inspect the recent test output", id: "cargo-test", lines: 50 }
babysit_check { description: "Find test failures", id: "cargo-test", pattern: "FAIL|ERROR", lines: 50 }
```

Tail and search results are capped at 200 lines and default to a 4 KB total
result cap; `babysit_check.maxBytes` can raise or lower that per call (up to
24 KB). A single explicitly waited-for subagent answer may use up to 24 KB;
multi-session wait results default to the 8 KB inline-output limit and can opt
into a larger cap with `maxBytes`. Foreground runs can apply `returnPattern` or
`returnLines` before output enters context, avoiding a follow-up check turn.
Pattern search returns the latest matching lines (`babysit log --grep`). Prefer a
targeted pattern over a broad tail, and do not read a potentially large log file
in full. Subagent crashes return structured errors plus the full log path, never
a raw RPC JSON tail.

The session widget is TUI-only: it is published only when Pi's extension
context reports `ctx.mode === "tui"`. In RPC mode (`pi --mode rpc`, for
example under babysit-app) no `setWidget` extension UI request is sent; RPC
clients list running children themselves and get session links from tool
results (`details.links`, below). Background completion
notifications and actionable warnings/errors remain enabled in RPC mode.

Every result of `babysit_run`, `babysit_check`, `babysit_wait`, `babysit_send`,
and `babysit_kill`, partial updates included, carries `details.links`: an array
of `{ "text": "<session id>", "url": "babysit://open?host=…&session=…" }`, one
entry per session the call concerns. That is the started session for
`babysit_run`, the sessions named by `id` / `ids` for the other tools, and the
listed sessions (at most 20) for `babysit_check` without an id. `text` is the
session id the tools use; `url` is the same link the session widget uses, with the
session's host. A call that names known sessions publishes them at once as a
partial update with empty content, and a started session is announced the same
way, so a client can link a long wait or a foreground run while it is still running.
`links` is absent when no session is known (for example when validation fails
before a session starts). RPC clients may show these links; they are not part
of the tool content the model sees.

Agents run in RPC mode with normal Pi session persistence enabled, using
Pi's configured session storage (by default `~/.pi/agent/sessions/`). Each agent
has its own Pi session, separate from its starter's and from babysit's output log.

All shell commands, including `pwd` and Git, go through `babysit_run`. Bundle
closely related tiny observations when doing so safely reduces tool turns. For
parallel checks, do not issue sibling `foreground: true` calls: start them with
`continueAfterStart: true` and collect them in one multi-session `babysit_wait`.
`babysit_run` is a sequential tool: a message that contains one runs all its
tool calls in order, so a `read` or `edit` after a foreground run sees what the
run wrote instead of racing it. A background run only starts in that slot; read
what it writes after its exit notification.
During fix loops, prefer targeted checks after each edit and one full validation
suite at the end. A background agent's answer is optional to read: its
starter is told when it settles, and its usage is rolled up either way.

### Subagent log format

A subagent's babysit log is Pi's `pi --mode rpc` stdout as-is: the standard
RPC event stream (JSONL), recorded through a pipe (workers started by older
versions through a PTY, whose lines end in `\r\n`). pi-babysit adds no records
and removes no fields. Parked-turn
detection reads `agent_end.messages`.

### Viewing a subagent transcript

To follow a subagent's transcript, stream its log into [pi-tail](https://github.com/yusukeshib/pi-tail), which
renders Pi's standard RPC event stream with Pi's own components. It is the same
on every host:

```sh
'babysit' [--host H] log -s ID --raw --follow | pi-tail
```

## Execution timeouts

Commands default to an absolute **60s execution timeout**, in both foreground
and background mode, locally and on remote hosts. Agents retain their **15m**
default, and may take `timeout: "none"` even when their first answer is waited
for inline (the wait ends with the answer, not the session). The babysit supervisor terminates the process when its deadline is
reached; a foreground call then returns the terminal result to the agent rather
than waiting forever. This is an execution limit, not an output-inactivity
limit or the quick-command background grace period.

Set a longer positive duration explicitly for slow work. Only an explicit
`timeout: "none"` disables the deadline, and for a process only in background
runs in interactive/RPC mode. It is rejected with `foreground: true` or in non-interactive
mode, which always waits inline. Empty strings, zero durations, `off`, and
`never` are rejected rather than forwarded as babysit's infinite-timeout aliases.

```text
babysit_run { description: "Run a long test suite", command: "bun test", foreground: true, timeout: "10m" }
babysit_run { description: "Start the development server", command: "bun run dev", name: "dev-server", timeout: "none", continueAfterStart: true }
```

`idleTimeout` remains disabled by default: a silent command is not necessarily
stuck. `babysit_wait.timeout` limits only that wait, not the underlying process,
and its default remains unlimited; the process's execution timeout still applies.
To wait for readiness of an intentionally unbounded server, set a finite wait
such as `babysit_wait { description: "Wait for server readiness", id: "dev-server", expect: "listening", timeout: "15s" }`.

## Process ownership, interruption, shutdown, and reload

An inline process wait (`foreground: true`, or process execution in a non-UI
mode) defaults to `lifecycle: "attached"`. If its owning `babysit_run` tool call
is interrupted through Pi's AbortSignal, pi-babysit terminates the supervised
process tree through the babysit session API and verifies persisted terminal
state before returning. Set `lifecycle: "detached"` explicitly only when a
foreground wait may be interrupted but the process must continue. Interactive
background starts are detached; `lifecycle: "attached"` therefore requires
`foreground: true` in interactive mode.

An explicit `babysit_wait` is only a waiter, not the process owner. Interrupting
it never terminates the process; call `babysit_kill` when termination is wanted.
This cooperative policy does not claim to detect an abrupt host `SIGKILL`.

Pi delivers steering only after the running tool calls finish, so a long
`babysit_wait` would otherwise hold back steering until it ends. When a
steering message is queued for the agent that is waiting—`babysit_send` with
mode `steer` to a subagent, budget wrap-up steering, or a user typing while the
agent works—`babysit_wait` returns early with "Wait interrupted: a steering
message is pending" and `details.steeringPending: true`. The waited-on sessions
keep running and their completion is still reported automatically; multi-waits
still report sessions that finished before the steering arrived. Queued
follow-up messages do not interrupt a wait because Pi delivers them only after
the agent stops. A parent waiting on a subagent is not interrupted by steering
sent to that subagent; only the steered agent's own waits return. A
`babysit_run { foreground: true }` wait returns early the same way: the process
(or agent) keeps running in the background and is not terminated, even with
lifecycle `attached`; its exit (or settle) is notified once, as for a
background start, and the result carries `[notify-on-exit]` so a run that ends
now is parked, not taken for the end of the task. Other long-running tool calls
are not interrupted and still deliver steering when they finish.

No agent is terminated because another agent or pi ended. A real Pi quit
terminates only processes started here that would otherwise never end, and
leaves the rest to finish on their own:

| session | on Pi quit |
| ------- | ---------- |
| process started here with an absolute timeout (the 60s default or any explicit duration) | keeps running until it exits or its timeout stops it |
| process started here with `timeout: "none"` | terminated |
| untracked process whose babysit `parent` chain reaches a process started here without passing through an agent or another tracked session | terminated |
| agent (any) | keeps running: it finishes its current task, then self-reaps after its idle grace (`reapAfter`), stops at its absolute `timeout` or at its budget; one with `timeout: "none"` and `reapAfter: "none"` is the user's to stop (babysit-app shows it) |
| reference (a session not started here: addressed by host and id, started with `noParent`, or from older metadata) | keeps running: never terminated; only an explicit `babysit_kill` stops it |

The decision uses the parent and timeout recorded in pi-babysit's own
metadata when the session was launched. Untracked work is looked for on
this machine and on remote hosts that still have an unresolved tracked
session; the parent chain stops at any other tracked session (an agent's
own pi cleans up after its commands when it quits). Workers left running stay tracked;
resuming the same Pi session reconnects to them and delivers their
completions.

Terminated workers are killed concurrently, so shutdown time does not grow
linearly when many sessions are active. Lifecycle transitions that keep
Pi running—`/reload`, `/new`, `/resume`, and `/fork`—leave detached workers
alone. Reloading or resuming the same Pi session reconnects to its sessions.

## Unexpected worker loss

If the babysit supervisor disappears without recording an exit, pi-babysit
normalizes the stale `running` state to `worker-dead` and returns immediately
instead of hanging. Possible causes include host process cleanup, endpoint
security, or a supervisor crash. For commands known to be safe and idempotent,
set `retryOnWorkerDeath: true` to retry once with a new session id. It is opt-in
because blindly rerunning an arbitrary command can duplicate side effects.

## How completion detection works

- **Process**: a 250ms poller watches for running→exited transitions and, once the
  parent agent is idle, injects one
  `pi.sendMessage(…, { triggerTurn: true, deliverAs: "steer" })` containing every
  deliverable exit observed in that poll (deduped via `meta/<id>.json`). Waiting
  for idleness prevents an immediately-following `babysit_wait` from racing the
  poller and receiving a duplicate completion; exits that happened during a run
  are delivered as soon as the agent settles. Status comes from the registry's
  persistent `babysit events` stream on every host, so polling spawns nothing per
  tick; a finished session's output is read once with `babysit log`. Background process calls emitted
  together in one assistant message automatically share a notification group
  when they end the turn and end on their own: runs with `timeout: "none"` or
  `continueAfterStart: true` are left out, so a server started next to a test
  run cannot hold back the test's completion. An explicit `notificationGroup`
  overrides this and requires a finite timeout. Group members wait for every
  currently running member to stop and then share one notification even when
  their exits span multiple polls.
  Finished sessions with nothing left to deliver are skipped by later polls,
  and metadata reads are cached (revalidated by file identity), so a Pi session
  with hundreds of finished workers stays cheap to poll.
  `babysit_kill` and an exit already reported by `babysit_wait` suppress the
  notification. Kill results are reconciled with persisted terminal state, so
  a backend escalation warning that arrives after the child has already exited
  does not produce a false failure followed by a redundant notification.
- **Agent**: `foreground: true` or `babysit_wait` re-checks the agent's RPC
  log for `agent_settled` every 100ms. A background task, or a message to an
  agent, that settles or exits before its answer was read emits one notice
  that the agent settled; reading the answer with `babysit_wait` is optional.
  Unlike `agent_end`, `agent_settled` cannot precede an automatic retry,
  compaction retry, or queued continuation. A settled run containing a
  **parked** toolResult — a `babysit_run { description, command }` result carrying the
  `[notify-on-exit]` marker — only means "turn
  parked awaiting a process-exit notification; pi resumes on its own", so the
  wait continues. The marker-bearing result may be followed by a short
  assistant note without defeating parked detection. Per-task byte offsets
  scope check/wait to the CURRENT task, and appended log bytes are parsed
  incrementally, which keeps follow-up tasks efficient.
- **Interrupted task**: an `agent_settled` with `aborted: true` (an Esc in
  babysit-app or pi, which also clears queued steering; `compact_context`,
  whose compaction aborts the run; any client's RPC `abort`) interrupts the
  task without ending it. No settle notice is sent, `babysit_wait` keeps
  waiting (a timeout says the agent is interrupted, compacting after an
  interruption, or working after one), and `babysit_check` shows the state.
  Whatever run starts next, whoever started it (the user's message after the
  Esc, the compaction's continuation, this pi's message), continues the same
  task; the task ends at its first settle that is not aborted (a model error
  of the aborted run, such as a cancelled retry, is then not its outcome;
  a task that nothing resumes keeps it in its exit diagnostic). That answer is
  labeled "answered after N interruption(s); resumed by: …" with the first
  line of the message that resumed it, because it may reply to that message
  rather than finish the task. `babysit_send` (mode `auto`) to an idle
  interrupted agent sends a prompt that resumes the same task; `mode: "task"`
  is refused until the task ends. An interrupted agent that nothing resumes
  is reaped after its idle grace like a finished one (not while it
  compacts), and its starter reports that it exited before completing.

Every RPC pi under babysit runs `self-reap.ts` (installed by pi-babysit when
`PI_BABYSIT_SUBAGENT=1`, or when `BABYSIT_SESSION_ID` is set and pi runs
with `--mode rpc`, as one babysit-app starts), which exits an idle finished
agent after a grace window using the same parked-turn rule, so an agent
waiting on a long build is never false-killed. Only an agent with a parent
is reaped: when the grace is up, it reads its current parent from babysit
(`babysit status --json`), because `babysit parent` can add, move or clear
it at any time. A top-level agent (started with `noParent`, by babysit-app,
or cleared with `babysit parent --clear`) stays, and so does one whose
parent lookup fails; it looks again after another grace, so a parent added
later is noticed within two graces. An interactive (TUI) pi is never
reaped. Before this exit, and before the budget exit
below, the agent runs the same cleanup as a pi quit (it terminates the
processes it started with `timeout: "none"` and the work their commands
started), for at most 20s; then it exits regardless. The tracked processes are
killed first, without waiting for a registry read. From the start of the exit,
the agent takes no new work: a prompt or steering message is handled without
a run (`babysit_send` reports that no answer will come) and tool calls are
blocked. Callers can set `reapAfter: "5m"` on
`babysit_run { description, profile: "subagent", task, reapAfter: "5m" }`; the
default is 120s for every agent (also one not started by babysit_run). The
starter hands the value to the agent as `PI_BABYSIT_REAP_AFTER`.
`reapAfter: "none"` (also `"off"`, `"0"`, or any zero duration such as `"0s"`)
disables idle reaping; the absolute
`timeout` still applies. Any new message cancels the idle timer. This differs
from `idleTimeout`, which kills based on lack of output, even during work. Give bounded
recon/review tasks at least one cost, turn, tool-call, or token budget; omit
budgets only for intentionally open-ended work.

Agents also run `self-limits.ts`, which enforces their optional task
budgets and time warning inside the agent, so they keep working after the
pi that started them has ended. The starter hands the limits over in the environment
(`PI_BABYSIT_TIMEOUT`, `PI_BABYSIT_MAX_COST`, `PI_BABYSIT_MAX_TURNS`,
`PI_BABYSIT_MAX_TOOL_CALLS`, `PI_BABYSIT_MAX_USAGE_TOKENS`); its poller no
longer watches them. A task starts with each prompt (the first task, or a
follow-up task from anyone) and ends when it settles without parking on a
background process and without being aborted (a run after an abort continues
the task with the same counters); budgets count its turns, tool calls, reported cost and
usage tokens, the same numbers check/wait show.
`maxUsageTokens` counts cumulative input, output, and cache-token usage, so
size it above the worker's initial context and expected calls. At 80% of a
limit the worker steers itself to wrap up; reaching the configured limit
steers it to stop calling tools and starts the hard grace immediately, even if
a wedged run cannot take the steering. An in-flight model call or parallel
tool batch can still overshoot. If the task is still running after a 90s
grace, the worker records `Subagent budget exceeded: <reason>` in its event
stream (check/wait show it as the task's error) and exits. Usage shown by
check/wait is the task's own.

### Usage roll-up

While a pi runs, its poller charges each agent it started (its recorded
parent is this pi) to this pi session whenever it sees the agent settle or
end. After each settle the agent is asked for its status, which includes its
session totals (`get_session_stats`: tokens and cost, the agents it started
included, since they roll up the same way); the increase since the last
charge is recorded with `pi.appendUsage` (kind `subagent`, noted with the
agent's id), which pi counts in the footer, `/session` and RPC session totals.
An agent that ended is charged its last reported totals. Tool results
(`foreground: true`, `babysit_wait`) carry no usage, so nothing is counted
twice. This is approximate by design: usage after the starter ended, or of an
agent killed before it reported, is not charged to anyone, tasks other agents
sent to the agent are charged to its starter, and references (no parent, or
another parent) are never charged here. A pi without `pi.appendUsage` charges
nothing.

Every agent's task also states the agent's absolute `timeout`: its stop time
in UTC and the time remaining, with `date -u` as the clock, so the worker can
plan its work instead of being cut off without notice. When 80% of the timeout
has elapsed (measured from the worker's start on its own host), the worker
steers its running task once to finish or return its best result. A follow-up
task that starts inside that window is told the remaining time at its start
instead: by the time note in its prompt when its prompt carries one (the
launcher's `mode: "task"` messages do), else by the same warning, added to
the task's first turn. `timeout: "none"` adds neither.

## Environment overrides

These exist for installation paths and tests; nothing needs to set them.

| Var | Default | Purpose |
| --- | ------- | ------- |
| `PI_BABYSIT_DIR` | `~/.pi-babysit` | pi-babysit metadata root (one directory per pi session; babysit sessions live in `~/.babysit`) |
| `PI_BABYSIT_BIN` | `pi` | agent binary for subagents |
| `PI_BABYSIT_CLI` | `babysit` | babysit binary |
| `PI_BABYSIT_QUICK_GRACE` | `2s` | interactive process grace before a still-running command is returned as background work; use `foreground: true` to wait explicitly |
| `PI_BABYSIT_RETENTION_DAYS` | `3` | at most once per day, remove safe terminal roots older than this (in a background child process, so session start never waits); set `0` to disable automatic retention |

Requires `babysit` 0.16.0 or newer and `pi` on `PATH`. The extension does **not**
auto-install `babysit`: if the binary is missing or too old, every tool fails
with install instructions (`cargo install --git
https://github.com/yusukeshib/babysit` or a prebuilt release), and a warning is
shown at session start. Point `$PI_BABYSIT_CLI` at a custom binary path if
needed.
