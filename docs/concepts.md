# Concepts

## How it works

The command runs under a background worker that owns the PTY, logs all output,
and serves a Unix control socket. Your terminal is just attached to it, so you
can detach, re-attach, and query from other terminals.

State lives in `~/.babysit/sessions/<id>/`; group sessions with `run --namespace`.
`status`, `log`, and `screenshot` work after the worker exits;
`send`, `key`, `restart`, and `kill` need it alive. `restart` returns once
the new instance runs; if it cannot start, the session ends as `killed` with
exit code 1 and the reason as its note. SIGTERM, SIGINT or SIGHUP sent to the
worker ends the session like `kill`. `send` writes the text and an Enter
as one unit and fails if the command has closed its stdin or does not read
it within 5 seconds. The text is written in pieces of at most 512 bytes,
each once the input has room for it, and no piece is started after the 5
seconds or once the failure is reported: the unwritten rest is discarded.
With plain pipes (`--no-tty`) a started piece never waits, so nothing
reaches the command after the failure beyond what its input already held. A
terminal can take a piece in part and wait for room; the rest of that one
piece (less than 512 bytes) then reaches the command when it reads again,
and later input (other sends, keystrokes of attached clients, the end of
input) waits behind it until then. Enter is what a
terminal sends for it, a carriage return, in a PTY session (the PTY gives
programs that read lines a line feed), and a line feed in a `--no-tty`
session.

`send --eof` ends the command's input instead, after any input already
queued, as the end of a file redirected to its stdin would: a `--no-tty`
session's stdin is closed, so the command reads end-of-file and later sends
fail; a PTY session gets the terminal's end-of-file character (normally
Ctrl-D, after a newline when the last line has none) and its terminal stays
open. It works for local and remote (`--host`) sessions. A program that
exits at the end of its input (a REPL, `cat`, `claude -p --input-format
stream-json`) thus ends cleanly instead of being killed.

The worker is the terminal of a PTY session, as tmux is for its panes: it
answers the command's status queries (`ESC [ 5 n`, and `ESC [ 6 n` with the
cursor position on its virtual screen) whether or not a client is attached.
Some programs wait for the answer; the Windows console that WSL puts
between a PTY and a Windows program prints nothing until it gets one. An
attached client removes these queries from what it writes to its terminal,
so the terminal does not answer as well.

A command that cannot be started (not found, not executable) fails `run`,
also with `-d`; the session records exit code 127 (not found), 126 (not
executable) or 1, with the reason as its note. 1 is also the code when
babysit's own setup fails before the command starts (its log or PTY cannot
be opened), whatever the cause.

Requests to a live worker (`status`, `screenshot`, `send`, `key`, `resize`,
`detach`, `restart`, `kill`) wait a bounded time for its answer, so a worker
that is stopped or wedged never hangs them: about 10 seconds, 15 for `send`
and `key`, 22 for `send --key`, which may first wait for another send of the
same key, and 45 for `restart` and `kill`, which may first wait for another
lifecycle action of the session. `status` and `screenshot` then fall back to
the state on disk, `expect --screen` keeps to its `--timeout`, and the others
fail saying that the outcome is unknown. A request line is limited to 64 MiB,
far above any `send` text the OS lets an argument carry.

`output.log` preserves the raw captured bytes. Its optional sibling
`output.timestamps.jsonl` records each successfully captured chunk as one
newline-terminated JSON array `[offset,length,timestamp]`: byte offset and byte
length in the raw log, followed by capture time in epoch milliseconds (not an
application event timestamp). Metadata appends with an existing raw log and
resets when that log is empty. Metadata failures disable timestamp recording
without interrupting output. Readers must tolerate missing, partial, or corrupt
metadata and uncovered bytes, including older logs; raw log commands remain
unchanged. A separate writer thread writes `output.log`, so a slow or full
disk never stops the command, live clients or resumed attaches (which get
the unwritten part from memory). If a write fails (a full disk), the writer
keeps the unwritten output in memory, up to 64 MiB per session, and retries
every second, also when no new output arrives; once writes succeed the log
continues exactly. Output past that bound is dropped oldest first: its range
becomes a hole in `output.log` (NUL bytes, so later offsets stay exact) and a
`[start,end]` row in `output.gaps.jsonl`. Text readers skip holes: `log`
shows a `[babysit: N bytes of output were lost here]` line, and `log --since`,
`--follow` and `expect` output `ESC _ babysit-lost:N ESC \` (no LF), which
stands for `N` raw bytes. While the writer is behind, offsets
(`send`'s `offset`, `status --json` `output_bytes`) are output offsets, and
`log --since`, `--follow` and `expect` get the output the log does not have
yet from the worker's memory once the log has not changed for 0.5 s, so a
session stays reachable on a full disk. Terminal replays (attach, `screenshot`) may get
the NULs, which terminals ignore. A failing write and any loss are recorded
as the session's note. `screenshot` of a `--no-tty` session renders each `\n` as a new line,
as a terminal would.

`-s <id>` selects a session; there is no "most recent" fallback. Inside the
wrapped command the id is exported as `$BABYSIT_SESSION_ID`.

Without `--id`, `run` generates a random id of 12 lowercase letters and
digits, unique across hosts in practice.

## State on disk

Session files hold command lines, working directories and output that often
contains secrets, so they are private whatever the umask. When a worker
starts, it creates the state root (`~/.babysit`) and `sessions/` with mode
0700, or removes group and other permissions from them if they exist and
belong to you (a symlinked root is followed; a directory owned by another
user is left as it is). Each session directory is 0700, and every file
babysit writes in it (`meta.json`, `status.json`, `output.log`,
`output.timestamps.jsonl`, `output.gaps.jsonl`, `note`, `title`, `size`,
`activity`) is 0600.
Session directories created by older versions keep their modes; the private
root protects them. `meta.json`, `status.json`, `note`, `title`, `size` and
`activity` are replaced atomically (a temp file, then a rename), so a reader
never sees a partial file.

A session is `dead` when its worker is gone without recording an exit: its
status is still `starting` or `running`, or it has no status file at all.
`list`, `events`, `status` and `prune` show or treat it as `dead`, and `wait`
exits 137 for it. `meta.json` records the worker's pid (`babysit_pid`) and
its process start time (`babysit_start`), so a pid reused by another process
(after a reboot or a crash), including another user's, does not make a dead
session look alive. The pid alone decides, so any process with that pid
keeps the session alive, when the start time is not recorded (a session
recorded by an older version) or cannot be read now (a platform other than
Linux and macOS, or a `/proc` that hides other users' processes). Readers
check the worker before they read the status, so a worker that records its
exit and then exits is never reported `dead`.

### A full disk

A session starts even when the disk is full (or over quota). If its worker
cannot create the session on disk, it creates it in the spill directory, a
memory-backed per-user directory: `$BABYSIT_SPILL_DIR` if set, else on
Linux `/dev/shm/babysit-spill-<uid>`. It must be a directory of yours that
others cannot write to (babysit creates it with mode 0700); otherwise it is
not used.
On other systems without `BABYSIT_SPILL_DIR` the launch fails with the
worker's error (for example `No space left on device`). Every command finds
a session there (`list`, `events`, `send`, `expect`, `log`, `kill`, ...),
and its control socket goes there too when the sockets directory refuses
one. Its log there is limited to 64 MiB; past that, output waits in the
worker's memory and is then lost, as for any session on a full disk (see
above). Once the disk has room, the session moves to
`~/.babysit/sessions/<id>`: its worker tries every 5 s while it runs and
once when it ends, and `babysit serve` moves finished sessions whose worker
is gone. A move copies the files to `~/.babysit/spill-moving/<id>`, then
renames that into place, so a reader sees the session complete in one place
or the other. The spill directory does not survive a reboot: a session that
finished there and was not moved before is lost.

`babysit put -s ID NAME` stores files under `~/.babysit/uploads/ID/`.
`prune` removes a session's uploads with the session, and a new session that
reuses an id starts without the files of an earlier session with that id.

## Idempotent send

`send --key KEY` sends at most once per key, so a client that lost the
answer (a dropped connection, a remote call that timed out) can repeat the
same send safely. A key is 1 to 256 bytes of any text, chosen by the client;
it is not interpreted. The session's worker keeps the outcome of each key in
memory (the last 1024 keys, the oldest forgotten first; also across
`restart`, not after the worker exits). A repeat of a key writes nothing and
reports the first send's outcome as a duplicate. A repeat that arrives while
the first send is still writing waits for it and reports its outcome. It
waits at most 7 seconds in all (longer than a send can take); if a send of
the key is still in progress then, it fails without writing, not recorded.

A key records its outcome once any byte may have been written. A send that
failed after that (it timed out after writing part of the text) is recorded
as failed: repeats fail with the same error, marked as a duplicate, and
write nothing. A failure that wrote nothing (the command had closed its
stdin, the send timed out before any piece of it was started, for example
while waiting behind other input or for room in the input, the session
does not exist or is not running) is not recorded, so the
same key can be retried. babysit never completes a partial write beyond
the piece in progress described above: what was
written stays as it is, and what to do about it (for example ending a
half-written line before sending again with a new key) is up to the client,
which knows the command's input format.

A worker started by a babysit that predates `--key` keeps running the old
binary after an upgrade. It rejects a keyed send before writing anything, and
`send --key` then fails with an error saying that the worker of the session
is too old for `send --key`; send without `--key` to such a session. A
babysit CLI that predates `--key` rejects the flag as a usage error (exit 2,
no JSON), also without writing.

With `--json`, every outcome babysit decides prints exactly one JSON object
on stdout. Success exits 0; every failure exits 1:

- sent: `{"sent": N, "offset": O, "duplicate": false|true}`;
- recorded failure, part of the input may have been written:
  `{"error": "…", "written": "maybe", "duplicate": false|true}` (`false`
  for the send that failed, `true` for repeats of its key);
- failure that wrote nothing, not recorded (the same key may be retried):
  `{"error": "…", "written": "none"}`;
- worker too old for `--key`, nothing written:
  `{"error": "…", "written": "none", "unsupported": "key"}`.

No object is printed only when babysit cannot know the outcome: the
connection to the worker broke after the request was sent or the worker did
not answer in time (see [How it works](#how-it-works)), a remote call
failed in transport (exit 255), or the CLI rejected its arguments, such as an empty or too long key (exit
2).
Repeating the send with the same key is then safe. The `error` text is for
people; decide by the other fields. Without `--json`, errors go to stderr,
a successful send prints nothing, and a duplicate success prints a note on
stderr.

## Parents

A session initially records the session it was started from as `parent`: `run` takes
the `$BABYSIT_SESSION_ID` it inherits, however many processes sit in between
(a shell, an agent and its tools). A session started from outside any
session has none. Remote `run` forwards it, so a parent can be on another
host; ids name sessions across hosts. The sessions of every host, joined by
`parent`, form one tree. `list --json` and `events` include `parent` (`null`
when there is none). A process that drops the environment (`env -i`, `sudo`)
starts a session without a parent. `run --no-parent` records none on purpose,
even inside a session, and starts a top-level session; sessions started from
within it still record it as their parent. With `--host`, it forwards no parent, so it works
with a remote babysit of any version.

`babysit parent -s CHILD NEW_PARENT` changes one link in the registry without
restarting the session or its children. The new parent must be running, on
CHILD's host or on another babysit host. babysit follows its ancestors to
rule out a cycle: those on CHILD's host are checked and the link is changed
under the registry lock, so changes on one host cannot form a cycle. A
parent or ancestor that is not there is looked up in every other babysit
host's `list --json` (through the local `serve`). The change is refused when
an id is on no host, on more than one, or not on any reachable host while
some host cannot be read (offline, unreachable, or a babysit older than
0.25.0, which does not report parents): the message names those hosts.
Nothing locks the other hosts, so the cross-host part of the check is a
snapshot: two changes on different hosts at the same moment can, rarely,
form a cycle. Readers tolerate one, a later change above it reports it, and
`babysit parent --clear` on one of its sessions breaks it. CHILD's host
needs babysit 0.55.0 or later for a parent or ancestor on another host; the
other hosts only answer `list`. `babysit parent -s CHILD --clear` removes the
link instead: the session becomes top-level, as if started with
`run --no-parent`. Neither transfers Pi's pending replies or usage records.

## Namespaces

`run --namespace NS` groups a session (letters, digits, `-`, `_`, `.`, `/`,
`:`; up to 128 characters). Without the flag, `run` uses `$BABYSIT_NAMESPACE`,
and a namespaced session exports `$BABYSIT_NAMESPACE` to its wrapped command,
so sessions started from inside it join the same namespace. Remote `run`
forwards the namespace explicitly.

`list`, `events`, `kill`, and `prune` accept `--namespace NS` (exact) or
`--namespace-prefix PREFIX`; without either they cover every session.
`kill --namespace NS` terminates every live session in the namespace except
the calling session (`$BABYSIT_SESSION_ID`), which it reports as skipped.
`prune --older-than DUR` only deletes sessions whose last state change is at
least that old. `list --recent DUR` and `events --recent DUR` report only
sessions that have not finished (starting, running, or dead without a
recorded exit) or whose last state change is within `DUR`, so a client can
skip a long history of finished sessions. `list --json` and `events` include a `namespace` field (`null`
when unset).

`list --json --cmd-max BYTES` and `events --cmd-max BYTES` shorten the `cmd`
field for clients that only show a command line: each element longer than
`BYTES` is cut at a UTF-8 character boundary at or before `BYTES` and gets `…`
appended, so the array keeps its length (the program and its first arguments
stay intact) while a long `sh -c` script no longer dominates the output. It
applies to every row, the `events` snapshot, and every `changed` session,
locally and over `--host`. Without the flag `cmd` is complete. With
`list --all-hosts` the rows are shortened locally after merging, so hosts
running an older babysit still list.

## Titles

`run --title TEXT` gives a session a human-readable title; `babysit title -s
ID TEXT` sets or replaces it later (also after the session finished), and
`babysit title -s ID --clear` removes it. Control characters (including
newlines and tabs) become spaces, whitespace runs collapse, and titles are cut
to 200 characters; an empty title is an error. `ls` shows the title in place
of the command, and `list --json` and `events` include a `title` field (`null`
when unset). Titles are stored in `~/.babysit/sessions/<id>/title`, are not
inherited by nested sessions, and remote `run` forwards `--title`.

## Activity

A session's program can report what it is doing: `babysit activity busy` while
it works and `babysit activity idle` while it waits (`-s ID` for another
session; without it, the session in `$BABYSIT_SESSION_ID`, so a wrapped command
reports its own). `babysit activity --clear` removes it, and `--host` sets it on
another host. babysit stores the value in `~/.babysit/sessions/<id>/activity`
without interpreting it; pi-babysit reports it for every pi under babysit
(busy while a run is in progress, idle otherwise).

`list --json` and `events` include `"activity": "busy"` or `"idle"` only
while the session is live (`alive`: starting or running with its worker
alive). The field is absent when no activity was set, after `--clear`, and
for a finished or dead session, whatever was stored last. A change is pushed
to `events` streams at the next scan, like any change of a live session.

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
where it stopped. Both also apply to a `--view-cmd` session, whose formatter
then gets the output from that point; an offset past the end of the output is
an error. A client that falls more than 4 MiB behind the session
catches up from `output.log` without a gap; a `--view-cmd` attach (or a
client older than protocol 1) is disconnected with an error instead. `detach`
removes clients even when they stopped reading. Piped stdin is kept across
remote reconnects while none of it was sent yet: input written before the
connection is ready, while reconnecting, or whose send failed when the
connection broke is delivered once connected. Once a connection has taken
piped input, nothing tells how much of it arrived, so losing that connection
ends the attach with an error instead of reconnecting (the session keeps
running). The end of a foreground remote `run`'s piped stdin is different:
when a lost connection took it but no input data, the next connection sends
it again, since losing it would leave the command waiting for input forever
(a pipe session ignores a second end; a PTY session sees a second
end-of-file if the first one did arrive). A protocol that must not lose
requests needs its own acknowledgement and retry; `send --key` (see
[Idempotent send](#idempotent-send)) delivers one request without
duplicating it when it has to be retried. `attach`, local or remote, forwards
piped stdin byte for byte (the Ctrl-\ Ctrl-\ detach hotkey is read only from
a terminal) and writes only session output to piped stdout (no terminal
cleanup sequences). Only a client whose stdout is a terminal gives the
session its size: a pipe client leaves the PTY at the size another terminal
or `--size` set. The child's stderr shares the stream with stdout, and
closing stdin does not close the child's stdin.

A foreground `run` is different: its stdin is the command's. When piped
stdin (not a terminal) reaches EOF, the command's input ends after the bytes
before it, so `babysit run -- bash -s < script` finishes. Such a run uses
pipes (`--no-tty`) unless `--tty` is given, as the command's stdin is then
that input, like `cmd < file` in a shell: its stdin is closed at the end
(later `send` fails). With `--tty` the command gets the terminal's
end-of-file character (Ctrl-D) instead, after a newline when the last line
had none, and the terminal stays writable; a line editor that switches the
terminal mode (bash's readline on Linux) may miss it. `run -d` and `attach`
never end the command's input.

`babysit [--host HOST] events` streams newline-delimited JSON over one connection. It emits a `hello` with `protocol: 1` (independent of the attach protocol), then a `snapshot` containing `sessions` in `list --json` format. Later scans emit `changed` with a `session` or `removed` with an `id`. These are differences between registry scans, not a replayable history. A line `{"sync":1}` on stdin forces a scan and returns `{"type":"synced","sync":1}` after any resulting changes, which include every change babysit made before the request. Scans check unfinished sessions every time but re-check a finished one only after babysit changes it (a note, a title, a parent) or prunes it, so their cost does not grow with the sessions ever run; a finished session's files edited or deleted by hand show only after a reconnect. Keep stdin open to continue watching; EOF ends the stream. On reconnect, replace your snapshot rather than treating a disconnect as a session exit. With `--recent DUR`, the snapshot and later `changed` events leave out sessions outside the window until they become recent again; a session once reported keeps streaming its changes and its `removed` after it ages out (aging out is not a removal). Without it, the snapshot holds every session ever run. Unfinished and recently finished sessions are found through an index, `<root>/live` and `<root>/finished`, which the first reader builds if it is missing.

## Reading output by offset

`log --since BYTES` reads the raw output log from a byte offset; with `--json`
it returns `{text, offset, done}`, where `offset` is the raw offset just after
the returned bytes, and `done` that the session had finished (or its worker
had died) before the read, so nothing follows. While the session runs, a
trailing truncated UTF-8 char or unterminated ANSI escape is held back until it
completes; once it has finished, nothing is held back. A CSI run ends at its
final byte, an nF run such as `ESC ( B` at the first byte after its
intermediates (`0x20`-`0x2f`) in `0x30`-`0x7e`, an OSC at BEL or at the next
ESC (such as ST's, `ESC \`), and DCS, SOS, PM and APC strings (`ESC P`,
`ESC X`, `ESC ^`, `ESC _`: sixel, kitty graphics) only at the next ESC (such
as ST's), as in the terminal parser that decodes text; CAN or SUB ends any
run. An escape run held back for more than 64 MiB (counted from
its ESC, the same bound as `expect`'s largest window) is output as it is, so a
stray escape start such as a program killed mid-write does not stall readers
or fill their memory. With `--grep`, a line
still being written is left for the next poll. With `--raw` and without
`--grep` and `--json`, the bytes of a `--since` or `--follow` read are written
unchanged; otherwise invalid UTF-8 becomes U+FFFD.

`--until BYTES` (with `--since`) ends the read after the line that holds byte
`BYTES-1`: output stops just after the first LF at index `>= BYTES-1`, or at
the current end of the log if there is none. No line starting at or after
`BYTES` is output, `--until 0` outputs nothing, and the log is not read past
that line. If `--until` is not after `--since`, the output is empty unless
`--since` lies inside the line that holds `BYTES-1`, which is then completed.

`--timestamps` (with `--since`, `--raw` and `--json`; also with `--until`)
adds `timestamps`: the capture rows `[start, length, unix_ms]` of
`output.timestamps.jsonl` that overlap the returned range `[--since, offset)`,
clipped to it. Rows from bytes outside that range are never returned, and only
the part of the sidecar that holds the range is read, so a reader that needs
the capture time of one line passes `--since` its start and `--until` its end.
Missing, malformed or non-UTF-8 sidecar rows are skipped; bytes no row covers
have no capture time. The session writes rows in offset order and the read
relies on it to find the range: a sidecar with out-of-order rows (corruption)
can lose rows near them.

`--skip-json K=V[,K=V...]` (repeatable, requires `--raw`) elides large JSONL
lines, such as `agent_end` events or `get_messages` responses of
`pi --mode rpc`, while keeping exact offsets:

```sh
$ babysit log -s rpc --raw --since 0 --json \
    --skip-json type=agent_end --skip-json type=response,command=get_messages
```

A complete line (ending in LF; a CR before it belongs to the line) is replaced
by the marker line `ESC _ babysit-skip:N ESC \` + LF, where `N` is the byte
length of the original line including its LF, when it begins (after optional
whitespace) with `{` and its leading members (dotted `K` for nested objects)
contain every `K` of one flag with exactly the string value `V`. Only the first
1 KiB of a line is read; members whose key and value are strings without
escapes count, numbers, `true`, `false` and `null` are skipped over, and the
scan stops at the first array value or anything unparsable. An object value is
descended into: its leading members count under the dotted path `parent.key`
(recursively, within the same 1 KiB, stopping at an array or anything
unparsable at any level), and once it ends the scan continues with the parent's
members after it. So `--skip-json type=message_start,message.role=toolResult`
matches
`{"type":"message_start","message":{"role":"toolResult","content":[...]}}`.
Below a key with an escape nothing counts. A `K` that is not seen within the
head does not match. Other lines are output byte for byte. A line is only
judged when its start is known: it starts at offset 0, or the byte before it is
an LF, so the first line of a `--since` read that starts inside a line passes
unchanged (see `--skip-partial` below). While the session runs, an unfinished
last line that could still be replaced (its first bytes do not decide yet, or
already match) is held back, and the `--json` offset stops before it; with
`--follow` it is written once it is complete. Once the session has finished,
such a line will never be complete and is output unchanged. An unfinished line
whose start already decides that it does not match is written as it arrives.

`--skip-partial` (requires `--raw` and `--since`; combines with `--follow`,
`--until` and `--skip-json`) is for readers that start inside a line and drop
everything up to its first LF, such as one that reads from `--since S-1` to
learn whether `S` is a line start. If `--since` is not 0 and the byte before it
is not an LF, the rest of that line, from `--since` through its LF, is replaced
by one marker `ESC _ babysit-skip:N ESC \` + LF, `N` being that byte count, so
offsets stay exact. The line is counted, never read into memory. When
`--since` is 0 or a line start, the flag has no effect. Until the line's LF is
in the log it is held back like an undecided `--skip-json` line: while the
session runs, the `--json` offset stays at `--since` (with `--follow` the
marker is written once the LF arrives); once the session has finished, the
line is output unchanged. With `--until`, a partial line that holds byte
`BYTES-1` (or runs into `--since` from before it) is the last line: the output
is that one marker.

`--last-kept BYTES` (requires `--raw`, `--since` and `--until`; combines with
`--skip-json` and `--json`; not with `--follow`, `--grep`, `--tail` or
`--timestamps`) reads only the end of the range, for a reader that wants the
last `BYTES` of lines that are not skipped before an offset when the end of the
log is dominated by huge skipped lines, so that no fixed byte window fits.
Scanning the log backwards from `--until`, judging each line by its head as
`--skip-json` does, it finds the latest line start `S` at or after `--since`
from which the lines that the `--until` read keeps (not replaced, not held
back; the line that holds byte `--until - 1` counts whole) hold at least
`BYTES` bytes, or the first line start at or after `--since` if they never do.
When `S` is after `--since`, the output starts with one marker for exactly
`[--since, S)` (which also covers a partial first line), followed by the
`--until` read from `S`; otherwise it is the `--until` read from `--since`
with `--skip-partial` behaviour. Offsets stay exact for a reader that starts
at `--since`, the `--json` offset and the hold-back of an unfinished last line
are those of `--until`, and the bytes before `S` are read from disk only to
find line starts and heads, never output.

## kill

On Unix, `kill` covers the isolated process group created for the wrapped
command. A descendant that deliberately daemonizes into a different process
group or session is outside that boundary.
