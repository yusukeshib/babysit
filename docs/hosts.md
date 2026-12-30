# Remote hosts

A remote host is a machine on your Tailscale tailnet running `babysit serve`,
addressed as `ts://<name>` with the global `--host`:

```console
$ babysit --host ts://devbox run -- pi
$ babysit --host ts://devbox list
$ babysit --host ts://devbox attach -s ab12
```

`--host local` is the default and runs directly. Any other value is an error:
SSH hosts are no longer supported (babysit 0.37.0). The embedding API remains
local-only.

A remote call runs in the babysit process itself: it asks the local
`babysit serve` to dial the host, then speaks the exec protocol to the remote
serve, which runs `babysit <args>` there. No `ssh` or helper process is
started.

A foreground remote `run` starts one detached worker on the remote machine and
then attaches to it. Keepalives detect a silent transport failure (such as
Wi-Fi loss) within roughly 10 seconds. Babysit then clears the stale
local display and shows the host, session, disconnect reason, offline duration,
raw-log offset, retry attempt, and backoff while reconnecting. The same process
and PTY continue remotely. Once connected, babysit replays the bounded raw
backlog to rebuild the terminal display, then resumes offset-based live output.
Keys typed while offline are discarded (piped stdin: see
[Line protocols over attach](concepts.md#line-protocols-over-attach)). Detach
at any time with `Ctrl-\ Ctrl-\`, including while reconnecting; pass
`attach --no-reconnect` to make a transport loss fatal. Reconnects retry
only failures of the connection: a broken or timed-out connection, an exec
call that reports a transport failure (exit code 255), or a remote bridge
killed by a signal (exit code 128 + n: the remote serve restarting or
shutting down). A refusal by the remote serve (for example of an unknown
peer) currently also reports exit code 255, so it is retried like a
transport failure. When the remote bridge answers that the attach cannot
work (the session is unknown there, or its supervisor is no longer running)
or exits with another code, the attach fails at once. A remote `attach`
takes its session from `-s`; it does not fall back to `$BABYSIT_SESSION_ID`,
which names a local session. The terminal is handled as for a local attach:
the session's status queries are not passed to your terminal, a `--no-tty`
session's lines start at column 0, and SIGTERM or SIGHUP restores the
terminal. SIGTERM, SIGHUP and the detach hotkey end the attach even while
the remote command does not read its input.
Sessions using `run --view-cmd` have a transformed stream without stable raw
byte offsets, so their remote attach returns an error after transport loss
instead of replaying duplicate output. `run -d` starts the remote worker without
attaching.

A remote command gets your stdin only when it reads it: `attach`, a foreground
`run` (both send keystrokes), `events` (sync requests) and `put` (the file).
A foreground `run` whose piped stdin ends also ends the remote command's
input, so `babysit --host H run -- bash -s < script` finishes.
Every other command (`list`, `status`, `log`, `send`, `expect`, …) runs like
`ssh -n`: local stdin is never read and the remote command sees EOF. So a call
such as `out=$(timeout 60 babysit --host H list --json)` from a background
process group of a terminal returns instead of stopping on SIGTTIN.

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

`ts://<name>` reaches the node `babysit-<name>`. The local `babysit serve`
dials the peer, so it must run on the client too.

- **Authorization:** both ends check ownership. serve only accepts
  connections from nodes owned by the same Tailscale user, and neither node
  may be tagged; the dialing side resolves `ts://<name>` only among such
  nodes, so a node of another user (or one shared into the tailnet) with the
  same name is never contacted. Two of your own nodes with the same name are
  an error. Tailnet ACLs still apply.
- **Environment:** remote commands inherit serve's environment, not a login
  shell. `serve install` records the current `PATH` in the service. They
  start in the home directory, as sshd does, whatever serve's own working
  directory is (`/` under launchd). serve's own variables are not passed
  on: `TS_AUTHKEY` (an auth key that logs a new node in without the login
  URL), `TS_CONTROL_URL` (another control server, such as Headscale),
  `BABYSIT_SERVE_TRACE` (an `EnvFilter` such as `ts_runtime=debug,warn`
  that writes the tailnet runtime's tracing to serve's log) and
  `BABYSIT_SERVE_LOCK_FD` (internal, see below).
- **One serve per host:** serve holds an exclusive lock on
  `~/.babysit/tailnet/serve.lock` for its whole life, through its own
  restarts (it hands the lock to its new image in `BABYSIT_SERVE_LOCK_FD`),
  so a second `babysit serve` fails with `already running` instead of
  taking over the node and its socket. A self-restart (see below) runs
  whatever binary is installed at serve's path by then. After a downgrade
  to a babysit older than 0.50.0, which does not know the lock, that old
  image keeps the lock's descriptor open and every remote command it
  starts inherits it, session workers included; once babysit is upgraded
  again, a new serve fails with `already running` until those commands
  exit (`fuser -v` or `lsof` on the lock file lists them). So after a
  downgrade, stop serve and start it again (for example with your service
  manager) instead of letting it restart itself: a freshly started old
  serve holds no lock and passes nothing on.
- **Gateway only:** sessions belong to their workers, so restarting or
  upgrading serve never stops them. On Linux this relies on the unit from
  `babysit serve install` 0.23.2 or newer (`KillMode=process`); with an older
  unit, systemd kills sessions started through serve along with it. Run
  `babysit serve install` once to update the unit (it reloads systemd before
  restarting, so that restart already spares running sessions); serve logs a
  warning while the unit is outdated. The current unit also has
  `OOMPolicy=continue`, so a command that the kernel kills for memory does
  not stop serve either.
- **Memory limit per session (Linux):** each session's worker moves into a
  systemd scope of its own (`babysit-<id>-<pid>.scope`) with `MemoryMax`, so
  a command that outgrows it is killed alone at once instead of stalling the
  host, serve's tailnet node included. `BABYSIT_MEMORY_MAX` sets the limit:
  unset means 50% of physical memory, a size (`8G`, `512M`) or a percentage
  (`75%`) sets it, `off` disables it. It is read from the environment of the
  process that starts the worker (for sessions started from another host,
  serve's). Without `busctl` or a user systemd manager sessions run without
  a limit.
- **Memory limit of all sessions (Linux):** the scopes are in a slice of
  their own, `babysit.slice` of the user manager, whose `MemoryMax` limits
  what all sessions of the user hold together; serve runs outside it. When
  it is reached, the largest process among all sessions is killed (SIGKILL),
  alone: its session goes on and carries a note that says so, also in serve's
  log. serve looks at least four times a second and does not wait for the last
  byte. It acts when processes, the kernel and tmpfs files together leave less than
  an eighth of the limit (at most 4 GiB) for file cache, or when, above half
  of the limit, programs have spent 10 seconds mostly reading back their own
  code and mapped files from disk. Without this every session would stand
  still long before the kernel kills anything. The kernel enforces the limit
  itself where memory grows faster than that or no serve runs; it may then
  kill more than one process.
  - `BABYSIT_MEMORY_MAX_TOTAL` sets the limit like `BABYSIT_MEMORY_MAX` above.
    The default leaves an eighth of physical memory outside, at least 1 and at
    most 8 GiB (a quarter below 4 GiB). There is one limit per user and host,
    and it lasts until a reboot: a session started with the variable set
    changes it for all, one started without it leaves it as it is. `off` runs
    that session outside the slice, neither counted nor killed for the others.
    `systemctl --user show babysit.slice -p MemoryMax` prints the limit.
  - Files in a tmpfs (`/tmp` on many systems, `/dev/shm`) count until they are
    deleted, also after the session that wrote them has ended. When they fill
    the slice so far that ending processes makes no room, serve kills none and
    says in its log how much they take. Delete them, or raise the limit.
  - Not counted: sessions that a babysit older than 0.65.8 started (they stay
    in `app.slice` until they end), what runs outside sessions, and what a
    session starts through a daemon (such as Docker containers).
- **Self-healing:** when the tailnet node stops answering, serve starts
  itself again as a fresh process (same pid), so nothing from the dead node
  is left running. The same restart follows a panic inside serve (in
  practice, in the tailnet runtime, which does not recover from one: the
  node keeps answering but connections to peers time out), and connection
  timeouts to peers that control reports online while the node itself is
  healthy, once they have reached at least two different peers and lasted
  a minute with no connection to or from a peer working in between. A
  panic restarts serve once it has been up for 30 seconds; connection
  timeouts restart it at most once every two minutes. One peer that never
  answers, or peers that restart (and so time out for a few seconds), do
  not restart serve: rebuilding the node would cut every other connection
  and make the peers that dial it time out in turn.
- **Control outages:** Tailscale control drops every node's connection at
  once now and then. The node reconnects by itself and its connections to
  known peers keep working meanwhile, so serve keeps it: it authorizes and
  dials peers with the node information it already has, logs
  `control has sent this node nothing` and later
  `control answers again`, and restarts only if control stays silent for
  another 5 minutes. Control sends each node a keepalive about once a
  minute; a control or DERP relay connection that has received nothing for
  2 minutes (a path that died without a reset, as after a reboot or a
  network change) counts as dead and is reconnected. (Before, such a
  connection looked open forever: the node stayed unreachable until serve
  was restarted by hand.) (Before 0.39.4, serve restarted every node within seconds of
  such a drop, and a restarted node could not get back on the tailnet until
  control answered again.)
- **UDP sockets that refuse sends (macOS):** a network content filter
  (endpoint security or VPN split tunneling) can make the node's UDP socket
  refuse every send for minutes without ever signalling it is writable
  again. The node drops refused datagrams instead of waiting, logs
  `udp socket refuses sends`, and after 5 seconds replaces the socket
  (`rebound it`). (Before 0.39.6, the node's direct UDP path stopped for
  good, usually right after a peer on the same LAN restarted: this Mac could
  no longer reach LAN peers until its serve restarted.)
- **DERP relay drops:** when a relay region's connection fails (for
  example `Connection reset by peer` after a network change), the node logs
  `derp connection failed; reconnecting` and reconnects after a backoff of
  1 second doubling up to 30 seconds. (Before 0.44.1, the region stayed
  disconnected until serve restarted. Peers whose home relay was in that
  region stayed reachable only while a direct path to them lasted, so
  hosts that other nodes could still reach timed out from this node.)
- **Compression:** command output is sent zstd-compressed (flushed per
  chunk, so streamed output such as `attach` and `log --follow` arrives
  without delay) when both ends run 0.24 or later; older peers on either
  side keep working uncompressed.
- **Input flow control:** input for a remote command (piped stdin of a
  foreground `run`, `put`) is sent within a 1 MiB window that the remote
  serve grants as the command takes it, so a command that does not read
  its stdin for a while holds the client back without looking like a lost
  connection. When either end predates this, the remote serve holds input
  back by not reading the connection, and gives up on the client after a
  minute in which the command takes no input. If the local stdin fails to
  read, the connection is dropped without an end of input, so the remote
  command is hung up rather than finishing on a truncated input, and the
  call exits 255 (unless the command's exit status had already arrived:
  then the call exits with it).
- **Large downloads:** `cat --host` fetches a file over 256 KiB in blocks
  of up to 8 MiB, and this machine's serve opens at most 8 such
  connections at a time for all processes together; further blocks wait
  their turn, first come first served, before they connect. Everything
  else (`list`, `attach`, `run`, small files) never waits. Without the limit,
  dozens of parallel downloads queued so much data ahead of other traffic
  on a slow path that new connections timed out. The limit counts what
  this machine downloads, not what other machines download from it, and
  needs both the command and the running serve to be new enough.
- **Paths:** traffic goes directly between the two nodes over UDP when
  NAT traversal succeeds (as between a Mac on a home network and a GCP
  VM), and through DERP relays otherwise, with more latency and less
  throughput. tailscale-rs still calls its NAT traversal a work in
  progress, so it falls back to DERP in more cases than Tailscale does.
- **Current limits of tailscale-rs:** after a peer's serve restarts, connections to it can fail for about a
  minute before they recover on their own.

`babysit hosts` lists the babysit nodes you can reach (same owner, untagged)
and probes each one; `babysit list --all-hosts` runs `list` locally and on all
of them (`--json` rows gain a `host` field). Nodes that Tailscale control
reports offline are not contacted: `hosts` shows them `offline` (`--json`:
`reachable: false`, `error: "offline"`) and `list --all-hosts` reports them
as not listed, at once instead of after the connect timeout. `babysit serve status` and
`babysit tailnet status` show the service and the node's state. Once the node
listens, `babysit tailnet status --json` also has `host`: this machine as other
machines address it (`ts://<name>`, as `babysit hosts` lists it). pi-babysit
uses it in `babysit://` links to sessions on this machine, so the links work
wherever they are opened; without it they name `local`.

### Host labels and descriptions

A host is addressed by its `ts://<name>` (the tailnet node name), which is an
identifier. Each host can also carry two lines of text about itself, so people
and agents can tell hosts apart and choose one by more than its name:

- a **label**: a human-readable name for people and for telling an agent which
  machine you mean ("Work Mac");
- a **description**: what the host is for and how it may be used ("T4 GPU; GPU
  builds and tests").

```sh
babysit host-label "Work Mac"                                  # this host
babysit host-description "T4 GPU; GPU builds and tests"       # this host
babysit --host ts://devbox-04 host-description "Shared; no long jobs"
babysit host-description              # print it
babysit host-description --clear      # remove it
```

The host keeps them itself (`~/.babysit/host-label`,
`~/.babysit/host-description`), so every client that asks sees the same, and
they are read on every request, so no restart is needed. Both are normalized
as a session title is (one line, at most 200 characters); `--json` prints
`{"label": …}` / `{"description": …}`. `babysit hosts` shows them in the LABEL
and DESCRIPTION columns (`--json`: `label` and `description`, null without
one, when the host could not be probed, or when it runs a babysit older than
0.40.0 for labels or 0.41.0 for descriptions), and `babysit tailnet status
--json` has this machine's. Commands still take the host (`--host
ts://<name>`).

### Usage

`babysit hosts --usage` also asks every reachable host for a snapshot of its
specs and current usage, printed as an indented line under each host:

```
HOST                LABEL   ADDRESS          STATUS               DESCRIPTION
ts://yusuke-t4      T4 box  100.116.113.22   ok (babysit 0.41.0)  T4 GPU; GPU builds and tests
    Linux (Ubuntu 22.04) x86_64 · cpu 3% of 4 (load 0.10) · mem 2.1/15.6 GiB · disk 80.0 GiB free of 193.7 GiB · gpu Tesla T4 0% 0.0/15.0 GiB
```

The snapshot has the OS and architecture, the CPU count, CPU usage sampled
over about 200 ms and the load averages, memory used and total, the free and
total space of the volume that holds the home directory, and each NVIDIA GPU's
utilization and memory (from `nvidia-smi`, with a 3 second limit; Apple GPUs
are not reported). `--json` rows gain `usage` (the snapshot, or `null`) and
`usage_error` (why there is none: the host is not reachable, or runs babysit
older than 0.41.0). There is no history: it is a snapshot for choosing a host.
`--include-self` lists this machine first (`--json`: `"self": true`); without
it, `hosts` lists only the other hosts, as before. pi-babysit's
`babysit_check { scope: "hosts" }` runs `babysit hosts --json --usage
--include-self`.
