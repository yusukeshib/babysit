---
name: babysit
description: Run supervised shell commands and independent Claude Code agent sessions with the babysit MCP tools; get woken when they finish. Use for long-running commands, servers, builds and test suites, parallel or delegated agent work, and anything that must outlive this turn.
---

# babysit tools

The babysit plugin gives this session five MCP tools: `babysit_run`,
`babysit_check`, `babysit_send`, `babysit_wait` and `babysit_kill`. Each tool
description carries its full guidelines. The essentials:

- Every call needs a short human-readable `description`.
- Use `babysit_run` for commands that last more than a few seconds instead of
  Bash. Give meaningful sessions a stable `name`.
- `foreground: true` waits and returns the result in the same call. Use it for
  one result you need now; never run sibling foreground runs in parallel.
- A background start returns at once. **End your turn** after it: when the
  process exits (or the agent settles), a babysit notification wakes this
  session with the result. Do not poll with `babysit_check` or sleep.
- `profile: "subagent"` with `task` starts an independent Claude Code agent,
  locally or on a tailnet `host`. An agent never stops because this session
  ends: only an explicit `babysit_kill`, its own budgets (`maxTurns`,
  `maxToolCalls`, `maxUsageTokens`, `maxCost`), its idle reap (`reapAfter`,
  default 120s) or the absolute `timeout` end it.
- `babysit_send` steers a running agent or gives a settled one a new task
  (with its full context); `keys: ["Esc"]` interrupts its turn.
  `babysit_wait` with `latest: true` reads an agent's latest answer. The usage
  of agents you start is charged to this session and reported by
  `babysit_check` without an id.
- `babysit_kill` with id `self` ends this session after the reply when the
  user asks to stop it.
- Never start an interactive (TUI) `claude` or `pi` from a command; use
  `claude -p` for one-shot runs and `profile: "subagent"` for agents.
- On exit, processes this session started with `timeout: "none"` are
  terminated; agents are not.
