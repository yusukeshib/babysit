# babysit

[![license](https://img.shields.io/badge/license-MIT-blue)](https://github.com/yusukeshib/babysit/blob/main/LICENSE)

Wrap a command in a PTY and control it from another terminal. The command runs
in the background under a worker that owns the PTY and records its output. From
anywhere you can read the output, screenshot the screen, send input, wait for
exit, or attach interactively.

Useful for scripts and coding agents that need to drive a command they didn't
start.

![babysit demo](assets/demo.gif)

```console
$ babysit run -d --json -- make local-ci   # {"id":"ab12"}
$ babysit log -s ab12 --tail 20
$ babysit screenshot -s ab12
$ babysit wait -s ab12
```

`babysit -- make local-ci` is the interactive shorthand. For scripting, use
`run -d --json` and capture the `id`.

## Install

Pick one.

From source (babysit is no longer published to crates.io; a git install
builds this repository, including any patched dependencies):

```sh
cargo install --locked --git https://github.com/yusukeshib/babysit
```

With Nix flakes:

```sh
nix profile install github:yusukeshib/babysit
```

Prebuilt binary via the install script:

```sh
curl -fsSL https://raw.githubusercontent.com/yusukeshib/babysit/main/install.sh | sh
```

The install script drops a prebuilt binary in `~/.local/bin` (override with
`BABYSIT_INSTALL_DIR`, pin with `BABYSIT_VERSION`). `babysit upgrade`
self-updates cargo/binary installs; Nix installs are managed by Nix.

The prebuilt macOS binaries are signed with a Developer ID (identifier
`dev.yusukeshib.babysit.cli`), so macOS privacy permissions granted to them
(Full Disk Access, Accessibility, Screen Recording) survive upgrades. Builds
from source carry only an ad-hoc signature, and macOS asks again after every
rebuild.

Run without installing: `nix run github:yusukeshib/babysit -- -- make local-ci`.

### Agent plugins

The binary ships the agent integrations, always at its own version. "Plugin"
is babysit's umbrella term; pi calls its kind an extension.

```sh
babysit plugin install pi      # pi-babysit, the pi extension (docs/pi.md)
babysit plugin install claude  # the Claude Code plugin (docs/claude.md)
babysit plugin list            # installed or not, version, directory
```

Both give the agent the same tools (`babysit_run`, `babysit_check`,
`babysit_send`, `babysit_wait`, `babysit_kill`); each starts agents of its own
kind (pi agents from pi, Claude Code agents from Claude Code), on this machine
or any babysit host. `babysit upgrade` refreshes every installed plugin.

## Subcommands

| Command | Description |
| --- | --- |
| `run` | Wrap a command in a PTY (`babysit -- <cmd>` shorthand; `-d` detached; `--json` prints the id) |
| `list` (`ls`) | List sessions; `--recent 1d` keeps unfinished ones and those changed within 1d; `--all-hosts` adds every tailnet host; `--cmd-max BYTES` shortens long `cmd` elements in `--json` (also on `events`) |
| `status` | Session state and exit code |
| `log` | Show output; `--tail`, `--grep`, `--follow`, `--since`/`--until` byte ranges, `--skip-json` to elide large JSONL lines (dotted keys match nested members), `--skip-partial` to elide the rest of the line `--since` starts in, `--last-kept` for the last N bytes of kept lines before `--until` |
| `screenshot` (`shot`) | Render the current screen; `--format plain\|ansi\|json`, `--trim` |
| `cat` | Print a file on the host (`--host` for another host); `-s ID` resolves a relative path in the session's directory; a path naming no file is retried as pi's `read` retries it (e.g. a macOS screenshot name typed with a plain space before `PM`); `--offset BYTES` resumes an interrupted download, `--length BYTES` stops after that many bytes, and `--size` prints the size; with `--host`, a large file is fetched over several connections at once |
| `digest` | Print a file's SHA-256 and size (`--host` for another host), found as `cat` finds it, to check a download |
| `put` | Write stdin to a new file for a session: `put -s ID NAME` writes `~/.babysit/uploads/ID/NAME` ("NAME 2.ext" if taken) and prints its path |
| `send` | Send text and Enter to stdin (`-n` no Enter; `--json`; `--key` sends at most once per key; `--eof` ends the input, closing a `--no-tty` session's stdin) |
| `key` | Send named keys (`Enter`, `Up`, `Esc`, `C-c`, `F1`, …) |
| `expect` | Block until a regex appears (`--screen` matches the rendered TUI) |
| `wait-idle` | Block until output is quiet for `--settle` |
| `wait` | Block until exit, return the exit code |
| `resize` | Resize the terminal (`COLSxROWS`) |
| `flag` / `unflag` | Flag a session for attention / clear it |
| `parent` | Change a session's parent without restarting it (`-s CHILD NEW_PARENT`, the parent on any babysit host), or remove it (`-s CHILD --clear`) |
| `title` | Set a session's title (`TEXT`) or remove it (`--clear`) |
| `activity` | Report what a session's program is doing (`busy` or `idle`) or remove it (`--clear`) |
| `restart` | Restart the command |
| `kill` | Terminate the command's process group (graceful signal, then forced escalation) and return only after exit is confirmed |
| `attach` / `detach` | Attach your terminal (detach: `Ctrl-\ Ctrl-\`; `--from-now`/`--since` skip the replay) / detach others |
| `prune` | Delete finished or dead sessions and their uploads |
| `upgrade` | Self-update (also refreshes installed plugins) |
| `plugin` | Agent integrations: `plugin install [--files-only]\|uninstall\|path <pi\|claude>`, `plugin list` |
| `hosts` | Babysit hosts on the tailnet and whether they answer (`--json`) |
| `serve` | Tailnet gateway for `--host ts://…`; `serve install\|uninstall\|status` |
| `tailnet` | `tailnet status` / `tailnet login` for the local serve |
| `config` | Shell completions: `eval "$(babysit config zsh\|bash)"` |

Each command documents its own flags and gotchas: `babysit help <command>`.
`babysit --help` covers the model and the typical agent loop.

## Build from source

```sh
cargo build --release   # target/release/babysit
```

## Docs

- [Concepts](docs/concepts.md): how it works, namespaces, titles, automation across hosts
- [Remote hosts](docs/hosts.md): tailnet hosts (`--host ts://<name>`)
- [pi extension](docs/pi.md)
- [Claude Code plugin](docs/claude.md)
- [Library use](docs/library.md)
