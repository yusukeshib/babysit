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

## How it works

The command runs under a background worker that owns the PTY, logs all output,
and serves a Unix control socket. Your terminal is just attached to it, so you
can detach, re-attach, and query from other terminals.

State lives in `~/.babysit/sessions/<id>/`; group sessions with `run --namespace`.
`status`, `log`, and `screenshot` work after the worker exits;
`send`, `key`, `restart`, and `kill` need it alive.

`output.log` preserves the raw captured bytes. Its optional sibling
`output.timestamps.jsonl` records each successfully captured chunk as one
newline-terminated JSON array `[offset,length,timestamp]`: byte offset and byte
length in the raw log, followed by capture time in epoch milliseconds (not an
application event timestamp). Metadata appends with an existing raw log and
resets when that log is empty. Metadata failures disable timestamp recording
without interrupting output. Readers must tolerate missing, partial, or corrupt
metadata and uncovered bytes, including older logs; raw log commands remain
unchanged.

`-s <id>` selects a session; there is no "most recent" fallback. Inside the
wrapped command the id is exported as `$BABYSIT_SESSION_ID`.

## Namespaces

`run --namespace NS` groups a session (letters, digits, `-`, `_`, `.`, `/`,
`:`; up to 128 characters). Without the flag, `run` uses `$BABYSIT_NAMESPACE`,
and a namespaced session exports `$BABYSIT_NAMESPACE` to its wrapped command,
so sessions started from inside it join the same namespace. Remote `run`
forwards the namespace explicitly.

`list`, `events`, `kill`, and `prune` accept `--namespace NS` (exact) or
`--namespace-prefix PREFIX`; without either they cover every session.
`kill --namespace NS` terminates every live session in the namespace.
`prune --older-than DUR` only deletes sessions whose last state change is at
least that old. `list --json` and `events` include a `namespace` field (`null`
when unset).

## Titles

`run --title TEXT` gives a session a human-readable title; `babysit title -s
ID TEXT` sets or replaces it later (also after the session finished), and
`babysit title -s ID --clear` removes it. Control characters (including
newlines and tabs) become spaces, whitespace runs collapse, and titles are cut
to 200 characters; an empty title is an error. `ls` shows the title in place
of the command, and `list --json` and `events` include a `title` field (`null`
when unset). Titles are stored in `~/.babysit/sessions/<id>/title`, are not
inherited by nested sessions, and remote `run` forwards `--title`.

## Automation across hosts

`run --cwd DIR` sets the working directory, and repeatable `--env NAME=VALUE` adds environment variables to the wrapped command. Do not pass secrets as command-line arguments. A successful detached launch has already registered its session.

### Line protocols over attach

`attach` also works as a byte pipe to a session started with `run --no-tty`,
e.g. a JSONL RPC server such as `pi --mode rpc`:

```sh
$ babysit --host ts://devbox run -d --no-tty --id rpc -- pi --mode rpc
$ my-client | babysit --host ts://devbox attach -s rpc --from-now | my-client
```

`--from-now` skips the backlog replay; `--since BYTES` starts at a raw-log
offset (from `status --json` `output_bytes`), so a client can resume exactly
where it stopped. Piped stdin is never dropped: input written before the
connection is ready, or while reconnecting, is delivered once connected. The
child's stderr shares the stream with stdout, and closing stdin does not close
the child's stdin.

`babysit [--host HOST] events` streams newline-delimited JSON over one connection. It emits a `hello` with `protocol: 1` (independent of the attach protocol), then a `snapshot` containing `sessions` in `list --json` format. Later scans emit `changed` with a `session` or `removed` with an `id`. These are differences between registry scans, not a replayable history. A line `{"sync":1}` on stdin forces a full scan and returns `{"type":"synced","sync":1}` after any resulting changes. Between syncs, scans check live sessions every interval but re-check finished sessions only after babysit changes one (a note, a title, a prune) and at least once a minute, so a session file edited by hand may take up to a minute to show without a sync. Keep stdin open to continue watching; EOF ends the stream. On reconnect, replace your snapshot rather than treating a disconnect as a session exit.

## Remote hosts over SSH

Pass an OpenSSH destination directly to global `--host`:

```console
$ babysit --host user@devbox run -- pi
$ babysit --host user@devbox list
$ babysit --host user@devbox attach -s ab12
```

SSH config aliases work too, so `--host dev` uses the `Host dev` entry from
`~/.ssh/config` (including its user, port, ProxyJump, and keys). The remote host
must already have a compatible `babysit` in its non-interactive PATH.

A foreground remote `run` starts one detached worker on the remote machine and
then attaches to it. SSH server-alive probes detect a silent transport failure
(such as Wi-Fi loss) within roughly 10 seconds. Babysit then clears the stale
local display and shows the host, session, disconnect reason, offline duration,
raw-log offset, retry attempt, and backoff while reconnecting. The same process
and PTY continue remotely. Once connected, babysit replays the bounded raw
backlog to rebuild the terminal display, then resumes offset-based live output.
Input typed while offline is discarded. Detach at any time with
`Ctrl-\ Ctrl-\`, including while reconnecting; pass `attach --no-reconnect` to
make a transport loss fatal.
Sessions using `run --view-cmd` have a transformed stream without stable raw
byte offsets, so their remote attach returns an error after transport loss
instead of replaying duplicate output. `run -d` starts the remote worker without
attaching.

A remote command gets your stdin only when it reads it: `attach`, a foreground
`run` (both send keystrokes), and `events` (sync requests). Every other command
(`list`, `status`, `log`, `send`, `expect`, …) runs like `ssh -n` over either
transport: local stdin is never read and the remote command sees EOF. So a call
such as `out=$(timeout 60 babysit --host H list --json)` from a background
process group of a terminal returns instead of stopping on SIGTTIN.

`--host local` is the default and runs directly without SSH. `ts://<name>`
selects the tailnet transport below; any other value is passed to `ssh` as its
destination. The embedding API remains local-only.

## Remote hosts over your tailnet

babysit can join your Tailscale tailnet itself (embedded
[tailscale-rs](https://github.com/tailscale/tailscale-rs), no OS-level
Tailscale, SSH, or public IP needed). On each host:

```sh
$ babysit serve install     # systemd user unit (Linux) / LaunchAgent (macOS)
$ babysit tailnet login     # open the printed URL once
```

The node is named `babysit-<short hostname>` (override with
`babysit serve --hostname NAME`); its keys live in `~/.babysit/tailnet/`. Then
from any other babysit host on the tailnet:

```sh
$ babysit --host ts://devbox run -- pi
$ babysit --host ts://devbox list
```

`ts://<name>` reaches the node `babysit-<name>`. Every `--host` feature works
the same as over SSH, including attach reconnects. The local `babysit serve`
dials the peer, so it must run on the client too.

- **Authorization:** serve only accepts connections from nodes owned by the
  same Tailscale user, and neither node may be tagged. Tailnet ACLs still
  apply.
- **Environment:** remote commands inherit serve's environment, not a login
  shell. `serve install` records the current `PATH` in the service.
- **Gateway only:** sessions belong to their workers, so restarting or
  upgrading serve never stops them. On Linux this relies on the unit from
  `babysit serve install` 0.23.2 or newer (`KillMode=process`); with an older
  unit, systemd kills sessions started through serve along with it. Run
  `babysit serve install` once to update the unit (it reloads systemd before
  restarting, so that restart already spares running sessions); serve logs a
  warning while the unit is outdated.
- **Self-healing:** when the tailnet node stops answering, serve starts
  itself again as a fresh process (same pid), so nothing from the dead node
  is left running. The same restart follows a panic inside serve (in
  practice, in the tailnet runtime, which does not recover from one: the
  node keeps answering but connections to peers time out) and two
  connection timeouts in a row to peers that control reports online while
  the node itself is healthy. A panic restarts serve once it has been up
  for 30 seconds; connection timeouts restart it at most once every two
  minutes, so a peer that never answers cannot cause a restart loop.
- **Compression:** command output is sent zstd-compressed (flushed per
  chunk, so streamed output such as `attach` and `log --follow` arrives
  without delay) when both ends run 0.24 or later; older peers on either
  side keep working uncompressed.
- **Paths:** traffic goes directly between the two nodes over UDP when
  NAT traversal succeeds (as between a Mac on a home network and a GCP
  VM), and through DERP relays otherwise, with more latency and less
  throughput. tailscale-rs still calls its NAT traversal a work in
  progress, so it falls back to DERP in more cases than Tailscale does.
- **Current limits of tailscale-rs:** after a peer's serve restarts, connections to it can fail for about a
  minute before they recover on their own.

`babysit hosts` lists the babysit nodes you can reach (same owner, untagged)
and probes each one; `babysit list --all-hosts` runs `list` locally and on all
of them (`--json` rows gain a `host` field). `babysit serve status` and
`babysit tailnet status` show the service and the node's state. Once the node
listens, `babysit tailnet status --json` also has `host`: this machine as other
machines address it (`ts://<name>`, as `babysit hosts` lists it). pi-babysit
uses it in `babysit://` links to sessions on this machine, so the links work
wherever they are opened; without it they name `local`.

## pi extension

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

Self-update: at session start the extension compares its version with the
local `babysit --version`. When they differ it runs
`babysit pi install --files-only` (rewrite the files without touching pi's
settings) once and asks you to run `/reload`. `babysit upgrade` does the same
right after replacing the binary when `~/.babysit/pi` exists, so running pi
sessions only need `/reload`. A failed refresh is reported as a warning and does
not fail the upgrade.

Quitting pi: by default (`PI_BABYSIT_ON_QUIT=keep`) a real pi quit terminates
only the workers in that pi session's namespace that would never end on their
own: processes started with `timeout: "none"`, subagents with neither a
timeout nor idle reaping, and workers without pi-babysit metadata. Subagents
finish their task and self-reap after their idle grace (or stop at their
timeout), and processes with a finite timeout keep running until they exit.
`PI_BABYSIT_ON_QUIT=terminate` terminates every worker in the namespace
instead. `/reload` and session switches terminate nothing. See
[pi/README.md](pi/README.md#process-ownership-interruption-shutdown-and-reload).

Migrating from npm: pi-babysit is no longer published to npm. Run
`babysit pi install`; it removes the `npm:@yusukeshib/pi-babysit` entry from
pi's settings before registering the local directory, so the two copies never
load together.

## Library use (embedding)

babysit is also a library. Everything is reached through a `Babysit` context — an
explicit handle to a state root. The library never reads the environment to find
its root; you pass it in. (The `babysit` binary uses
`~/.babysit`, via `Babysit::from_home`.)

```rust
use babysit::Babysit;

# async fn demo() -> anyhow::Result<()> {
let bs = Babysit::new("/path/to/state"); // explicit root, no env
let id = /* spawn */ "job".to_string();
for s in bs.list_sessions().await? {
    println!("{} {}", s.id, s.state);
}
bs.kill(Some(id), false).await?;
# Ok(()) }
```

Embedders (e.g. [`looop`](https://github.com/yusukeshib/looop)) compute their own
root and call `Babysit::new`, so a babysit-backed tool never has to share the
global `~/.babysit`.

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

Run without installing: `nix run github:yusukeshib/babysit -- -- make local-ci`.

## Subcommands

| Command | Description |
| --- | --- |
| `run` | Wrap a command in a PTY (`babysit -- <cmd>` shorthand; `-d` detached; `--json` prints the id) |
| `list` (`ls`) | List sessions; `--all-hosts` adds every tailnet host |
| `status` | Session state and exit code |
| `log` | Show output; `--tail`, `--grep`, `--follow`, `--since` |
| `screenshot` (`shot`) | Render the current screen; `--format plain\|ansi\|json`, `--trim` |
| `send` | Send text to stdin (`-n` no newline; `--json`) |
| `key` | Send named keys (`Enter`, `Up`, `Esc`, `C-c`, `F1`, …) |
| `expect` | Block until a regex appears (`--screen` matches the rendered TUI) |
| `wait-idle` | Block until output is quiet for `--settle` |
| `wait` | Block until exit, return the exit code |
| `resize` | Resize the terminal (`COLSxROWS`) |
| `flag` / `unflag` | Flag a session for attention / clear it |
| `title` | Set a session's title (`TEXT`) or remove it (`--clear`) |
| `restart` | Restart the command |
| `kill` | Terminate the command's process group (graceful signal, then forced escalation) and return only after exit is confirmed |
| `attach` / `detach` | Attach your terminal (detach: `Ctrl-\ Ctrl-\`; `--from-now`/`--since` skip the replay) / detach others |
| `prune` | Delete finished or dead sessions |
| `upgrade` | Self-update (also refreshes an installed pi extension) |
| `pi` | Install the pi extension: `pi install [--files-only]\|uninstall\|path` |
| `hosts` | Babysit hosts on the tailnet and whether they answer (`--json`) |
| `serve` | Tailnet gateway for `--host ts://…`; `serve install\|uninstall\|status` |
| `tailnet` | `tailnet status` / `tailnet login` for the local serve |
| `config` | Shell completions: `eval "$(babysit config zsh\|bash)"` |

Each command documents its own flags and gotchas: `babysit help <command>`.
`babysit --help` covers the model and the typical agent loop.

On Unix, `kill` covers the isolated process group created for the wrapped
command. A descendant that deliberately daemonizes into a different process
group or session is outside that boundary.

## Build from source

```sh
cargo build --release   # target/release/babysit
```
