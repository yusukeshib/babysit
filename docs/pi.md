# pi extension

The [pi](https://github.com/earendil-works/pi) extension pi-babysit (in
[`pi/`](pi/README.md)) ships inside the binary and always has the binary's
version.

```sh
babysit pi install
```

writes it to `~/.babysit/pi/` (each file atomically; files no longer shipped
are removed) and registers that directory with pi (`pi install ~/.babysit/pi`)
unless pi already lists it. Without `pi` on `PATH` it writes the files and
prints the `pi install` command to run. `babysit pi path` prints the
directory, and `babysit pi uninstall` unregisters and deletes it.

Updating: `babysit upgrade` runs `babysit pi install --files-only` (rewrite
the files without touching pi's settings) right after replacing the binary
when `~/.babysit/pi` exists; pi sessions started afterwards load the new
files. A failed refresh is reported as a warning and does not fail the
upgrade.

Sessions and ownership: pi-babysit uses no babysit namespaces. Ownership is
babysit's `parent` link: a pi agent session (`pi --mode rpc` run directly)
without a parent is a top-level agent the user owns, which babysit-app lets
the user control; a session with a parent belongs to that parent. With
`babysit_run { profile: "subagent" }` an agent starts either as a subagent of
this pi (`owner: "self"`, the default) or as a top-level agent for the user
(`owner: "user"`), on any tailnet host. `babysit_check`, `babysit_send`,
`babysit_wait` and `babysit_kill` address any session on any host by `host`
and babysit id (another pi's agents included), and
`babysit_check { scope: "agents" }` lists the agent sessions on every host;
`babysit_check { scope: "hosts" }` lists the hosts with their labels,
descriptions and usage, to choose where to run; `babysit_run`'s guidelines
tell the agent to check it before work that takes more than a few minutes
or needs a GPU, and to say why when it stays local.
Messages to an agent that is not this pi's own subagent start with a sender
line naming the sending agent. Commands may never start an interactive (TUI)
pi. A pi that does not run under babysit has no `BABYSIT_SESSION_ID`, so its
subagents have no parent and babysit-app shows them as top-level agents. See
[pi/README.md](pi/README.md#ownership-parent-owner-and-host).

Limits: a subagent enforces its own task budget (`maxCost`, `maxTurns`,
`maxToolCalls`, `maxUsageTokens`) and its time warning inside its own pi,
from limits handed over in its environment at launch, so they hold after the
pi that started it has ended; babysit still enforces the absolute timeout.
Agents start on a remote host only when it runs babysit 0.43.0 or newer.

Quitting pi: a real pi quit terminates only that pi session's own workers
that would never end on their own: processes started with `timeout: "none"`,
subagents with neither a timeout nor idle reaping, and untracked sessions
whose babysit parent chain leads to one of its processes (work its commands
started with `babysit run`). Subagents finish their task and self-reap after
their idle grace (or stop at their timeout), processes with a finite timeout
keep running until they exit, and `owner: "user"` agents and other sessions
addressed by host and id are never terminated except by an explicit
`babysit_kill`. `/reload` and session switches terminate nothing. See
[pi/README.md](pi/README.md#process-ownership-interruption-shutdown-and-reload).

Migrating from npm: pi-babysit is no longer published to npm. Run
`babysit pi install`; it removes the `npm:@yusukeshib/pi-babysit` entry from
pi's settings before registering the local directory, so the two copies never
load together.
