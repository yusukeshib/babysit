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

- `.mcp.json`, `dist/mcp-server.mjs`: the MCP server: the tools and the
  poller that queues notifications.
- `hooks/hooks.json`, `dist/hook.mjs`: notification delivery (PostToolUse
  wake-up, Stop, UserPromptSubmit), activity, the Bash guard against TUI
  agents, the quit cleanup (SessionEnd), and inside an agent its budget, time
  warning and idle reap.
- `skills/babysit/SKILL.md`: when and how to use the tools.

The bundles in `dist/` are built from `src/` with `bun build.ts` and
committed; `bun build.ts --check` verifies they match.
