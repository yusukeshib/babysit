# pi extension

The [pi](https://github.com/earendil-works/pi) extension pi-babysit (in
[`pi/`](pi/README.md)) ships inside the binary and always has the binary's
version. babysit installs it as a plugin ("plugin" is babysit's umbrella
term for its agent integrations; pi calls its kind an extension; see
[claude.md](claude.md) for the Claude Code plugin). `babysit pi
install|uninstall|path` still works as a hidden alias of the commands below.

```sh
babysit plugin install pi
```

writes it to `~/.babysit/pi/` (each file atomically; files no longer shipped
are removed) and registers that directory with pi (`pi install ~/.babysit/pi`)
unless pi already lists it. Without `pi` on `PATH` it writes the files and
prints the `pi install` command to run. `babysit plugin path pi` prints the
directory, and `babysit plugin uninstall pi` unregisters and deletes it.

Updating: `babysit upgrade` runs `babysit plugin install pi --files-only` (rewrite
the files without touching pi's settings) right after replacing the binary
when `~/.babysit/pi` exists; pi sessions started afterwards load the new
files. A failed refresh is reported as a warning and does not fail the
upgrade.

Agents: pi-babysit uses no babysit namespaces. Every agent is an
independent pi agent session (`pi --mode rpc` run directly), started with
`babysit_run { profile: "subagent", task }` on any tailnet host. babysit
records the starting pi's session as the agent's `parent`, which babysit-app
uses to show the agent under its starter; `noParent: true` passes
`babysit run --no-parent`, so the agent is top-level there, and changes
nothing else. An agent's first task and every message to an agent start with
a sender line naming the sending agent, and a human may message any agent
through babysit-app. Agents may start agents of their own (there is no depth
limit). An agent's answer is optional to read: its starter is told when it
settles, and `babysit_wait` returns the answer. Any agent can read another
agent's latest answer, whoever asked, so a replacement lead can take over
workers whose starter is gone: `babysit_check` on an agent shows the final
answer of its most recent settled task, labeled with that task's sender line
and settle time, and `babysit_wait { latest: true }` returns it (at once
when the agent is settled, else once it settles) unless the agent still owes
this pi the answer to its own message. `babysit_check`,
`babysit_send`, `babysit_wait` and `babysit_kill` address any session on any
host by `host` and babysit id (another pi's agents included), and
`babysit_check { scope: "agents" }` lists the agent sessions on every host;
`babysit_check { scope: "hosts" }` lists the hosts with their labels,
descriptions and usage, to choose where to run; `babysit_run`'s guidelines
tell the agent to check it before work that takes more than a few minutes
or needs a GPU, and to say why when it stays local. Commands may never start
an interactive (TUI) pi. A pi started a session when the session's recorded
parent is that pi's babysit session (`BABYSIT_SESSION_ID`); a pi that does
not run under babysit has none, so nothing counts as started there. See
[pi/README.md](pi/README.md#agents-parent-and-host).

Limits: every agent gets the same defaults (timeout 15m, idle reap after
120s), and any agent may be given a `timeout`, `reapAfter` and a task budget
(`maxCost`, `maxTurns`, `maxToolCalls`, `maxUsageTokens`). The agent enforces
its budget, its time warning and its idle reap inside its own pi, from limits
handed over in its environment at launch, so they hold after the pi that
started it has ended; babysit still enforces the absolute timeout. The idle
reap applies only while babysit records a parent for the agent, read when the
grace is up (`babysit parent` can change it at any time); a top-level agent,
or any RPC pi under babysit without a parent, is never idle-reaped. Before an
agent exits at its idle reap or its budget, it runs the same cleanup as a pi
quit (below), for at most 20s, and from then on takes no new message or tool
call. Agents
start on a remote host only when it runs babysit 0.43.0 or newer.

Activity: every pi under babysit (`BABYSIT_SESSION_ID` set: an agent, or a
top-level agent started by babysit-app) reports `babysit activity busy` while
a run is in progress and `idle` once it settles (aborted or not) and at session
start, in the background and never blocking pi, so `list --json` and `events`
show which agents are working. See
[pi/README.md](pi/README.md#activity-of-a-pi-under-babysit).

Usage: while a pi runs, it charges each agent it started to its own session
(`pi.appendUsage`, counted in the footer, `/session` and RPC session totals)
whenever it sees the agent settle or end: the increase of the agent's session
totals (`get_session_stats`, which include the agents that agent started).
Usage after the starter ended, or of an agent killed before it reported, is
not charged to anyone.

Quitting pi: no agent is terminated because another agent or pi ended. A
real pi quit terminates only processes that pi started with
`timeout: "none"`, and untracked sessions whose babysit parent chain leads to
one of its processes (work its commands started with `babysit run`).
Processes with a finite timeout keep running until they exit, and sessions
addressed by host and id are never terminated except by an explicit
`babysit_kill`. `/reload` and session switches terminate nothing. See
[pi/README.md](pi/README.md#process-ownership-interruption-shutdown-and-reload).

Migrating from npm: pi-babysit is no longer published to npm. Run
`babysit plugin install pi`; it removes the `npm:@yusukeshib/pi-babysit` entry from
pi's settings before registering the local directory, so the two copies never
load together.
