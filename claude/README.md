# babysit plugin for Claude Code

Gives Claude Code the [babysit](https://github.com/yusukeshib/babysit) tools
`babysit_run`, `babysit_check`, `babysit_send`, `babysit_wait` and
`babysit_kill` (with pi-babysit's parameters and semantics), independent
Claude Code agent sessions on any babysit host, exit notifications that wake
Claude, and a usage ledger for the agents a session starts.

Install it with the babysit binary (the plugin is always the binary's version):

```sh
babysit plugin install claude
```

This writes the plugin to `~/.babysit/claude` (a one-plugin marketplace named
`babysit`) and runs `claude plugin marketplace add ~/.babysit/claude` and
`claude plugin install babysit@babysit`. `babysit upgrade` updates it;
`babysit plugin uninstall claude` removes it. A host that runs Claude agents
needs it too.

See [docs/claude.md](https://github.com/yusukeshib/babysit/blob/main/docs/claude.md)
for how it works and where it differs from pi-babysit.

## Contents

Its MCP server and hooks are hidden subcommands of the babysit binary, run as
`babysit` from the `PATH` Claude Code runs with; its one code file, the
session band's hooks module, runs inside Claude Code. A host needs only
`claude` and babysit.

- `.mcp.json` (`babysit claude mcp`): the MCP server: the tools and the
  poller that queues notifications.
- `hooks/hooks.json` (`babysit claude hook <Event>`): notification delivery (PostToolUse
  wake-up, Stop, UserPromptSubmit), activity, the Bash guard (every
  direct shell command goes through `babysit_run`), the quit cleanup (SessionEnd), and inside an agent its budget, time
  warning and idle reap.
- `hooks/register.tsx` (`babysit claude widget`): the session band above the
  prompt, one row per running session this session started, its id a
  `babysit://` link that babysit-app opens. `types/index.d.ts` declares its
  state.
- `skills/babysit/SKILL.md`: when and how to use the tools.
