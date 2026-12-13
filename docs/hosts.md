# Remote hosts

## Remote hosts over SSH

Pass an OpenSSH destination directly to global `--host`:

```console
$ babysit --host user@devbox run -- pi
$ babysit --host user@devbox list
$ babysit --host user@devbox attach -s ab12
```

SSH config aliases work too, so `--host dev` uses the `Host dev` entry from
`~/.ssh/config` (including its user, port, ProxyJump, and keys). The remote host
must already have a compatible `babysit` in its non-interactive PATH, and the
remote user's login shell must be a POSIX shell (sh, bash, dash, zsh, ksh):
sshd runs the command line through it, and babysit quotes arguments for POSIX
shells. fish and csh/tcsh treat backslashes and newlines inside single quotes
differently and can mangle arguments; use the tailnet transport below for such
hosts (it passes arguments without a shell).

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

The node is named `babysit-<short hostname>`; `babysit serve install --hostname
NAME` names it `babysit-NAME` instead (`ts://NAME`), and a later `serve install`
without `--hostname` keeps that name. Its keys live in `~/.babysit/tailnet/`, so
a rename keeps the same node. Then
from any other babysit host on the tailnet:

```sh
$ babysit --host ts://devbox run -- pi
$ babysit --host ts://devbox list
```

`ts://<name>` reaches the node `babysit-<name>`. Every `--host` feature works
the same as over SSH, including attach reconnects. The local `babysit serve`
dials the peer, so it must run on the client too.

- **Authorization:** both ends check ownership. serve only accepts
  connections from nodes owned by the same Tailscale user, and neither node
  may be tagged; the dialing side resolves `ts://<name>` only among such
  nodes, so a node of another user (or one shared into the tailnet) with the
  same name is never contacted. Two of your own nodes with the same name are
  an error. Tailnet ACLs still apply.
- **Environment:** remote commands inherit serve's environment, not a login
  shell. `serve install` records the current `PATH` in the service. They
  start in the home directory, as over SSH, whatever serve's own working
  directory is (`/` under launchd).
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
