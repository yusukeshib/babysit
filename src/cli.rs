use clap::{Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

#[derive(Parser, Debug)]
#[command(
    name = "babysit",
    version,
    about = "Wrap a shell command in a PTY and expose it to external agents via subcommands",
    long_about = LONG_ABOUT,
    arg_required_else_help = true,
)]
pub struct Cli {
    /// Run on another host: `ts://<name>` for a tailnet host running
    /// `babysit serve` (default: local)
    #[arg(long, global = true, default_value = "local", value_name = "HOST")]
    pub host: String,

    #[command(subcommand)]
    pub command: Command,
}

/// Shown on `babysit --help`. Written so an AI agent can read it once and know
/// the whole model + the loop for driving an interactive command to completion.
const LONG_ABOUT: &str = "\
Wrap a command in a PTY and drive it from outside — built for an AI agent to run
an interactive/long-running command, watch it, type into it, and finish the task,
with a human able to step in.

MODEL
  The command runs under a headless background worker that owns the PTY, records
  all output to a log, and serves a per-session control socket. Your terminal (or
  an agent's `babysit` calls) are just clients of that worker, so you can detach,
  re-attach, and query state from anywhere. State lives in ~/.babysit/sessions/<id>/
  (group sessions with `run --namespace`; label one with `run --title` or
  `babysit title -s ID TEXT`).

SELECTING A SESSION
  `run --json` prints the session id as JSON. Other commands take `-s <id>`;
  there is no most-recent fallback, so name the session you mean. Inside the
  wrapped command the id is in $BABYSIT_SESSION_ID, so nested calls can omit -s.

AGENT LOOP (typical)
  1. babysit run -d --json -- <cmd>    start detached; capture .id from the JSON
  2. babysit expect -s ID 'prompt>'    block until the program is ready
     babysit wait-idle -s ID           …or block until output settles
  3. babysit screenshot -s ID --trim   read the CURRENT screen (TUIs redraw in place)
     babysit log -s ID --tail 50       …or the raw output stream
  4. babysit send -s ID --json 'text'  type a line; returns {sent, offset}
     babysit key  -s ID Down Down Enter press named keys (arrows, Esc, C-c, F1…)
  5. babysit expect -s ID --since OFF 're'   wait for the reply race-free, using
                                             the `offset` returned by step 4
  6. repeat 2–5 until done, then:
     babysit wait -s ID                block for the exit code

  Poll cheaply: `status --json` reports `output_bytes` and `screen_seq`; if they
  haven't changed, nothing moved — no need to re-fetch a screenshot. Blocking
  commands (expect, wait-idle) time out after 30s by default so a stuck program
  can't hang you; pass --timeout 0 to wait indefinitely.

MATCHING TUIs vs STREAMS (gotchas)
  • `expect` scans the raw OUTPUT STREAM. Full-screen TUIs (menus, pickers)
    redraw in place, so the text you SEE isn't a contiguous run in the stream —
    use `babysit expect --screen 're'`, which matches the rendered screen grid.
  • Don't `expect` the text you just `send`: the PTY usually echoes your input
    back, so you'd match your own keystrokes. Wait for the program's reply
    marker instead.
  • `wait-idle` measures output VOLUME, so a spinner/progress bar that keeps
    redrawing never settles. For those, poll `screenshot`'s `screen_hash`
    (stable until the on-screen text changes) instead.

HUMAN HANDOFF
  Stuck or need approval? `babysit flag -s ID 'why'` marks the session (shown with
  a ⚑ in `babysit ls`); a human runs `babysit attach -s ID` to take over, then
  detaches (Ctrl-\\ Ctrl-\\). Clear it with `babysit unflag -s ID`.

PI EXTENSION
  `babysit pi install` installs the pi extension (pi-babysit, same version as
  this binary) into ~/.babysit/pi and registers it with pi.

MORE
  Every command has more flags than the loop above shows — run
  `babysit help <command>` (e.g. `babysit help expect`) before guessing.
";

/// Session selector flag, shared across read/operate subcommands.
///
/// Resolution: --session arg → $BABYSIT_SESSION_ID env. There is no
/// "most recently active" fallback — a missing selector errors out.
#[derive(clap::Args, Debug, Clone)]
pub struct SessionSel {
    /// Session id (defaults to $BABYSIT_SESSION_ID; required otherwise)
    #[arg(short = 's', long, value_name = "ID")]
    pub session: Option<String>,
}

/// Namespace filter flags, shared by list/events/kill/prune.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct NamespaceSel {
    /// Only sessions in this namespace
    #[arg(long, value_name = "NS", conflicts_with = "namespace_prefix")]
    pub namespace: Option<String>,
    /// Only sessions whose namespace starts with this prefix
    #[arg(long = "namespace-prefix", value_name = "PREFIX")]
    pub namespace_prefix: Option<String>,
}

impl NamespaceSel {
    pub fn filter(self) -> anyhow::Result<crate::session::NamespaceFilter> {
        crate::session::NamespaceFilter::from_flags(self.namespace, self.namespace_prefix)
    }
}

#[derive(Subcommand, Debug)]
// Parsed once per invocation: the size of `Run` costs nothing.
#[allow(clippy::large_enum_variant)]
pub enum Command {
    /// Internal: report remote transport compatibility
    #[command(name = "__remote-info", hide = true)]
    RemoteInfo,
    /// Internal: report this host's specs and current usage as JSON
    #[command(name = "__host-info", hide = true)]
    HostInfo,
    /// Internal: watch the memory of all sessions, as `babysit serve` does.
    #[command(name = "__memory-guard", hide = true)]
    MemoryGuard,
    /// Internal: bridge stdin/stdout to a session control socket
    #[command(name = "__remote-bridge", hide = true)]
    RemoteBridge {
        #[command(flatten)]
        sel: SessionSel,
    },
    /// Internal: run a command on `ts://<name>` with this process's stdio
    /// (kept for babysit processes started before 0.37.0)
    #[command(name = "__tailnet-exec", hide = true)]
    TailnetExec {
        name: String,
        /// Do not read stdin; the remote command sees EOF at once (`ssh -n`)
        #[arg(long)]
        no_stdin: bool,
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Wrap a shell command in a PTY and expose it via the other subcommands
    Run {
        /// Session id to assign (default: auto-generated). Must be unique;
        /// allowed characters: ASCII letters, digits, `-`, `_`, `.`.
        #[arg(long, value_name = "ID")]
        id: Option<String>,
        /// Group the session under this namespace (default:
        /// $BABYSIT_NAMESPACE). Wrapped commands inherit it through
        /// $BABYSIT_NAMESPACE, so sessions they start join the same namespace.
        #[arg(long, value_name = "NS")]
        namespace: Option<String>,
        /// Internal: the session this one is started from, handed on to a
        /// remote host or the detached worker (default: $BABYSIT_SESSION_ID,
        /// which babysit gives every command it wraps). Recorded as the
        /// session's `parent`.
        #[arg(long, value_name = "ID", hide = true)]
        parent: Option<String>,
        /// Record no parent, even when started from inside a session
        /// ($BABYSIT_SESSION_ID is set): the session is a top-level one.
        /// Wrapped commands still get its own id in $BABYSIT_SESSION_ID, so
        /// sessions they start record it as their parent.
        #[arg(long = "no-parent", conflicts_with = "parent")]
        no_parent: bool,
        /// Human-readable title for the session, shown by `ls` instead of the
        /// command (change it later with `babysit title`). Control characters
        /// become spaces, whitespace runs collapse, and it is cut to 200
        /// characters; must not be empty. Not inherited by nested sessions.
        #[arg(long, value_name = "TEXT")]
        title: Option<String>,
        /// Run detached: start the command in the background and return
        /// immediately. babysit keeps supervising it; query later with
        /// `babysit log`/`status`.
        #[arg(short = 'd', long)]
        detach: bool,
        /// Internal: session id handed down by the parent when it re-execs
        /// itself to run detached. Not for direct use.
        #[arg(long = "detached-id", value_name = "ID", hide = true)]
        detached_id: Option<String>,
        /// Internal: state root handed down by the parent when it re-execs
        /// itself to run detached, so the worker reconstructs the same context
        /// without reading the environment. Not for direct use.
        #[arg(long = "root", value_name = "DIR", hide = true)]
        root: Option<String>,
        /// Run with plain pipes instead of a PTY. Programs that detect a
        /// non-tty then emit clean, line-oriented output — nicer for log
        /// scraping (e.g. by an agent). Disables interactive/TUI rendering.
        /// A foreground run whose stdin is piped or redirected (not a
        /// terminal) uses pipes too, as the command's stdin is then that
        /// input, like `cmd < file` in a shell; `--tty` keeps the PTY.
        #[arg(long = "no-tty")]
        no_tty: bool,
        /// Run in a PTY even when stdin is not a terminal (see --no-tty).
        #[arg(long, conflicts_with = "no_tty")]
        tty: bool,
        /// Auto-terminate the command after this long (e.g. 30s, 10m, 2h).
        /// A safety valve for unattended runs that may hang.
        #[arg(long, value_name = "DUR")]
        timeout: Option<String>,
        /// Auto-terminate if the command produces no output for this long
        /// (e.g. 30s, 5m) — catches hangs an absolute --timeout can't. Both
        /// run on the monotonic clock: time the machine sleeps does not count.
        #[arg(long = "idle-timeout", value_name = "DUR")]
        idle_timeout: Option<String>,
        /// Initial terminal size as COLSxROWS for deterministic TUI layout
        /// (default 80x24; an attaching client whose stdout is a terminal
        /// overrides it).
        #[arg(long, value_name = "COLSxROWS")]
        size: Option<String>,
        /// Pipe the attach view through this shell command before it reaches an
        /// attached client (e.g. a JSONL→human formatter). Both the replayed
        /// backlog and the live stream are transformed; only the interactive
        /// attach/stream view is affected — the recorded log and screenshots
        /// stay raw, so `log`/`screenshot` and machine scrapers are unaffected.
        #[arg(long = "view-cmd", value_name = "CMD")]
        view_cmd: Option<String>,
        /// Print the session id as JSON (`{"id":"..."}`) instead of the human
        /// banner — the machine-readable way for an agent to capture the id.
        #[arg(long)]
        json: bool,
        /// Working directory on the execution host
        #[arg(long, value_name = "DIR")]
        cwd: Option<std::path::PathBuf>,
        /// Environment variable for the wrapped command (repeatable; not for secrets)
        #[arg(long, value_name = "NAME=VALUE", value_parser = parse_env)]
        env: Vec<(String, String)>,
        /// The command to wrap, plus its arguments
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            num_args = 1..,
            required = true
        )]
        cmd: Vec<String>,
    },
    /// List all babysit sessions
    #[command(alias = "ls")]
    List {
        #[command(flatten)]
        ns: NamespaceSel,
        /// Only sessions that have not finished (including dead ones) or
        /// whose last state change is within this long (e.g. 1d, 12h)
        #[arg(long, value_name = "DUR")]
        recent: Option<String>,
        #[arg(long)]
        json: bool,
        /// With --json: cut each `cmd` element longer than BYTES at a UTF-8
        /// character boundary at or before BYTES and append `…`; the `cmd`
        /// array keeps its length. Without this flag `cmd` is complete
        #[arg(long, value_name = "BYTES")]
        cmd_max: Option<usize>,
        /// Continuously refresh the list in place (like `watch`), until
        /// interrupted with Ctrl-C. Ignored with --json.
        #[arg(short = 'w', long)]
        watch: bool,
        /// Refresh interval for --watch (e.g. 500ms, 2s).
        #[arg(long, value_name = "DUR", default_value = "1s")]
        interval: String,
        /// Also list every babysit host on the tailnet (see `babysit hosts`);
        /// JSON rows gain a `host` field
        #[arg(long = "all-hosts", conflicts_with = "watch")]
        all_hosts: bool,
    },
    /// List babysit hosts on the tailnet reachable with `--host ts://<name>`,
    /// with their labels and descriptions (see `host-label`,
    /// `host-description`)
    Hosts {
        #[arg(long)]
        json: bool,
        /// Also report each host's specs and current usage (OS, CPU, memory,
        /// disk, NVIDIA GPUs); slower, as each host samples its CPU
        #[arg(long)]
        usage: bool,
        /// Also list this machine, first (JSON: `"self": true`)
        #[arg(long = "include-self")]
        include_self: bool,
    },
    /// Set, clear or show this host's label: a human-readable name for the
    /// machine ("Work Mac"), shown by `hosts` beside its `ts://<name>` and
    /// by babysit-app. With --host ts://<name>, that host's label
    #[command(name = "host-label")]
    HostLabel {
        /// New label. Control characters become spaces, whitespace runs
        /// collapse, and it is cut to 200 characters; must not be empty.
        /// Without it (and --clear), print the label
        #[arg(value_name = "TEXT", conflicts_with = "clear")]
        text: Option<String>,
        /// Remove the label
        #[arg(long)]
        clear: bool,
        /// Print `{"label": …}` (null without one)
        #[arg(long)]
        json: bool,
    },
    /// Set, clear or show this host's description: one line on what the host
    /// is for and how it may be used ("T4 GPU; GPU builds and tests"), shown
    /// by `hosts` and babysit-app. With --host ts://<name>, that host's
    /// description
    #[command(name = "host-description")]
    HostDescription {
        /// New description. Control characters become spaces, whitespace runs
        /// collapse, and it is cut to 200 characters; must not be empty.
        /// Without it (and --clear), print the description
        #[arg(value_name = "TEXT", conflicts_with = "clear")]
        text: Option<String>,
        /// Remove the description
        #[arg(long)]
        clear: bool,
        /// Print `{"description": …}` (null without one)
        #[arg(long)]
        json: bool,
    },
    /// Stream a session snapshot and subsequent changes as newline-delimited JSON
    Events {
        #[command(flatten)]
        ns: NamespaceSel,
        /// Only report sessions that have not finished (including dead ones)
        /// or whose last state change is within this long (e.g. 1d, 12h). A
        /// session once reported stays reported: its later changes and its
        /// removal still stream after it ages out
        #[arg(long, value_name = "DUR")]
        recent: Option<String>,
        /// Cut each `cmd` element longer than BYTES at a UTF-8 character
        /// boundary at or before BYTES and append `…`, in the snapshot and
        /// every `changed` session; the `cmd` array keeps its length
        #[arg(long, value_name = "BYTES")]
        cmd_max: Option<usize>,
        /// Registry scan interval (e.g. 200ms, 2s)
        #[arg(long, default_value = "200ms", value_name = "DUR")]
        interval: String,
    },
    /// Show status of a session
    ///
    /// `--json` reports `output_bytes` (the output's length in raw-log bytes,
    /// also while the log is behind a full disk) and `screen_seq` (a
    /// counter bumped on every output chunk). Poll cheaply: if neither changed
    /// since your last check, the command produced nothing new — no need to
    /// re-screenshot. `screen_seq` is live-only; it is `null` once the worker
    /// has exited. Use `output_bytes` as the `--since` offset for `expect`/`log`
    /// to read only what arrives after a point. `alive` and `status` are as in
    /// `list --json`: a `running` state whose worker died is `status: "dead"`.
    #[command(aliases = ["st", "info"])]
    Status {
        #[command(flatten)]
        sel: SessionSel,
        #[arg(long)]
        json: bool,
    },
    /// Show recent output from the wrapped command
    ///
    /// `--since`/`--until` read a range of the raw output log by byte offset;
    /// with `--json`, `offset` is the raw offset just after what was output,
    /// to resume from. With `--raw` and without `--grep` and `--json`, the
    /// bytes that `--since` or `--follow` read are written unchanged.
    ///
    /// `--skip-json` is for JSONL output such as `pi --mode rpc`: a complete
    /// line whose leading string members (dotted paths into nested objects)
    /// match one rule is replaced
    /// by the marker line `ESC _ babysit-skip:N ESC \` + LF, where N is the
    /// byte length of the original line including its LF. Offsets stay those
    /// of the original log.
    ///
    /// `--skip-partial` is for readers that start inside a line and drop its
    /// rest: that rest is replaced by one such marker, N = its bytes from
    /// `--since` through its LF.
    ///
    /// `--last-kept BYTES` reads only the end of a `--since`/`--until` range:
    /// enough whole lines that are not skipped to hold BYTES, with everything
    /// before them as one marker.
    #[command(alias = "logs")]
    Log {
        #[command(flatten)]
        sel: SessionSel,
        /// Last N lines (default: full). With --follow, start streaming at
        /// the last N lines (like `tail -f`)
        #[arg(long, conflicts_with = "since")]
        tail: Option<usize>,
        /// Only show lines matching this regex (applied before --tail)
        #[arg(long, value_name = "REGEX")]
        grep: Option<String>,
        /// Include raw ANSI escapes (default: stripped). With --since or
        /// --follow and without --grep and --json, the log bytes are written
        /// unchanged. Otherwise output is UTF-8: invalid bytes become U+FFFD,
        /// so the length of the text can differ from the raw byte count;
        /// resume from `offset`, never from a length computed from the text.
        #[arg(long)]
        raw: bool,
        /// Only output bytes after this raw-log offset. Pair with --json to
        /// get the new offset back for incremental polling. While the session
        /// runs, a trailing truncated UTF-8 char or unterminated escape is
        /// held back until it completes (an escape run longer than 64 MiB is
        /// output as it is). With --grep, a line still being written is left
        /// for the next poll.
        #[arg(long, value_name = "BYTES")]
        since: Option<u64>,
        /// With --since, stop after the line that holds byte BYTES-1: output
        /// ends just after the first LF at index >= BYTES-1 (or at the current
        /// end of the log). No line that starts at or after BYTES is output;
        /// 0 outputs nothing. The log is not read past that line.
        #[arg(
            long,
            value_name = "BYTES",
            requires = "since",
            conflicts_with_all = ["follow", "grep", "tail"]
        )]
        until: Option<u64>,
        /// Replace each complete JSONL line whose leading members (dotted K
        /// for nested objects) have every K with exactly the string value V
        /// by a marker line `ESC _ babysit-skip:N ESC \` + LF (N = original
        /// line length including its LF). Only members whose key and value
        /// are strings without escapes count; numbers, true, false and null
        /// are skipped over; the scan stops at the first array value or
        /// anything unparsable and reads at most the line's first 1 KiB.
        /// Repeat for alternatives (a line matching any one flag is skipped).
        /// A dotted K such as message.role names a member of a nested object:
        /// an object value is descended into (within the same 1 KiB), and the
        /// scan continues with the members after it once it ends. A first
        /// line whose start lies before --since is not judged (see
        /// --skip-partial). While the session runs, an unfinished last line
        /// that could still be replaced is held back (the JSON offset stops
        /// before it); once it has finished, such a line is output unchanged.
        /// Requires --raw.
        #[arg(
            long = "skip-json",
            value_name = "K=V[,K=V...]",
            requires = "raw",
            conflicts_with_all = ["grep", "tail", "timestamps"]
        )]
        skip_json: Vec<crate::rawlog::SkipRule>,
        /// If --since lies inside a line (the byte before it is not an LF),
        /// replace the rest of that line by one marker line `ESC _ babysit-skip:N ESC
        /// \` + LF, N = its bytes from --since through its LF. The line is
        /// counted, not read into memory. No effect when --since is 0 or a
        /// line start. Until its LF arrives the line is held back as for
        /// --skip-json (the JSON offset stays at --since); once the session has
        /// finished, a line without an LF is output unchanged. With --until,
        /// output ends after the marker if the line holds byte --until - 1.
        /// Requires --raw and --since.
        #[arg(
            long = "skip-partial",
            requires_all = ["raw", "since"],
            conflicts_with_all = ["grep", "tail", "timestamps"]
        )]
        skip_partial: bool,
        /// Output only the end of the --since/--until range: scanning the log
        /// backwards from --until, start at the latest line start S at or
        /// after --since from which the lines that are not skipped (by
        /// --skip-json) hold at least BYTES bytes, or at the first line start
        /// at or after --since if they never do. When S is after --since, the
        /// bytes [--since, S) are output as one marker line `ESC _
        /// babysit-skip:N ESC \` + LF first, so offsets stay exact; the rest
        /// is the --until read from S, with --skip-partial behaviour. Skipped
        /// lines are judged by their heads and never output. Requires --raw,
        /// --since and --until.
        #[arg(
            long = "last-kept",
            value_name = "BYTES",
            requires_all = ["raw", "since", "until"],
            conflicts_with_all = ["follow", "grep", "tail", "timestamps"]
        )]
        last_kept: Option<u64>,
        /// Stream new output live until the session exits (like tail -f).
        #[arg(short = 'f', long, conflicts_with = "json")]
        follow: bool,
        /// Emit JSON `{text, offset, done}` instead of raw text. `offset` is
        /// the raw-log byte offset where the text ends (pass it to `--since`);
        /// `done` means the session had finished, so nothing follows.
        #[arg(long)]
        json: bool,
        /// With `--since --raw --json`, add `timestamps`: capture rows
        /// `[start, length, unix_ms]` clipped to the returned raw-byte range
        /// [--since, offset). Only the sidecar rows of that range are read;
        /// pair with --until to time a single line.
        #[arg(long, requires_all = ["since", "raw", "json"], conflicts_with_all = ["grep", "follow"])]
        timestamps: bool,
    },
    /// Capture the current visible screen of the wrapped command.
    ///
    /// Unlike `log` (which replays the raw output stream), this renders a
    /// virtual terminal grid — so TUIs that redraw in place (menus, full-screen
    /// apps) come out as the single frame currently on screen.
    ///
    /// `--format json` also carries `screen_seq` and `screen_hash`. `screen_seq`
    /// bumps on every output chunk (even identical redraws); `screen_hash` only
    /// changes when the on-screen *text* changes — so equal hashes across two
    /// frames mean the screen is genuinely settled (useful for spinners/progress
    /// bars that `wait-idle` can't detect). It is a fixed function of the text
    /// (64-bit FNV-1a), so the session's worker and a newer CLI agree on it.
    #[command(alias = "shot")]
    Screenshot {
        #[command(flatten)]
        sel: SessionSel,
        /// Output format: plain text, ANSI (color escapes kept), or structured JSON
        #[arg(long, value_enum, default_value = "plain")]
        format: ShotFormat,
        /// Drop trailing blank lines and trailing whitespace (smaller output)
        #[arg(long)]
        trim: bool,
    },
    /// Print a file on this host to stdout, byte for byte (with `--host`, a
    /// file on that host)
    ///
    /// `~` and `~/…` start at the home directory. A relative path starts at
    /// the working directory of the session given with `-s` (where its
    /// command was started), else at the current directory. Only a regular
    /// file is printed: a directory, FIFO, socket or device is an error.
    ///
    /// To resume an interrupted download, append from the bytes already
    /// received and check the result against `digest`:
    ///
    ///   babysit --host ts://A cat --offset "$(wc -c < f)" PATH >> f
    ///   babysit --host ts://A digest PATH   # compare with `babysit digest f`
    ///
    /// With `--host`, a large file is fetched in blocks over several
    /// connections at once (one connection's throughput is bounded by its
    /// round-trip time), and printed in order: what arrived before an error
    /// is still the file's start, so `--offset` resumes it as above. The
    /// download ends at the size the file had when it started.
    Cat {
        /// Resolve a relative PATH against this session's working directory
        #[arg(short = 's', long = "session", value_name = "ID")]
        session: Option<String>,
        /// Start at this byte instead of the beginning. An offset equal to
        /// the file's size prints nothing; one past its end is an error.
        #[arg(long, value_name = "BYTES", default_value_t = 0)]
        offset: u64,
        /// Print at most this many bytes (fewer where the file ends first)
        #[arg(long, value_name = "BYTES")]
        length: Option<u64>,
        /// Print the file's size in bytes instead of its contents
        #[arg(long, conflicts_with_all = ["offset", "length"])]
        size: bool,
        /// The file to print
        path: String,
    },
    /// Print the SHA-256 and size of a file on this host (with `--host`, a
    /// file on that host), to check a `cat` download
    ///
    /// Prints `<sha256 hex>  <size>  <path>`. PATH is found as `cat` finds
    /// it. The file is read once, from start to end; a file that changes
    /// meanwhile gives a digest of neither version.
    Digest {
        /// Resolve a relative PATH against this session's working directory
        #[arg(short = 's', long = "session", value_name = "ID")]
        session: Option<String>,
        /// Print `{"path", "size", "sha256"}` as JSON instead
        #[arg(long)]
        json: bool,
        /// The file to digest
        path: String,
    },
    /// Write stdin to a new file for a session on this host (with `--host`,
    /// on that host) and print its absolute path
    ///
    /// The file is `~/.babysit/uploads/<session id>/NAME`. An existing file
    /// is never replaced: the new one is named "NAME 2.ext", "NAME 3.ext", …
    /// like the Finder does. NAME is a plain file name (no `/`, no control
    /// characters). The file appears only once stdin has ended and the data
    /// is synced to disk: a `put` whose stdin fails, or that gets SIGHUP,
    /// SIGINT or SIGTERM before it links the file into place, stores nothing.
    /// From then on a signal no longer stops it, and the file is stored.
    Put {
        #[command(flatten)]
        sel: SessionSel,
        /// The file name to write
        name: String,
    },
    /// Block until the wrapped command exits, then return its exit code
    ///
    /// Exits 137 if the session's worker died without recording an exit.
    Wait {
        #[command(flatten)]
        sel: SessionSel,
        /// Give up waiting after this long; exits 124 (e.g. 30s, 10m). No
        /// default — `wait` blocks until exit; guard long unattended runs with
        /// `run --timeout`/`--idle-timeout`. `0`/`none` also mean wait forever.
        #[arg(long, value_name = "DUR")]
        timeout: Option<String>,
    },
    /// Restart the wrapped command
    #[command(alias = "r")]
    Restart {
        #[command(flatten)]
        sel: SessionSel,
        /// Emit a JSON result instead of a human message
        #[arg(long)]
        json: bool,
    },
    /// Terminate the wrapped command
    ///
    /// With --namespace or --namespace-prefix (and no -s), terminates every
    /// live session in the namespace instead of one session, except the
    /// calling session ($BABYSIT_SESSION_ID), which is reported as skipped.
    #[command(alias = "stop")]
    Kill {
        #[command(flatten)]
        sel: SessionSel,
        #[command(flatten)]
        ns: NamespaceSel,
        /// Emit a JSON result instead of a human message
        #[arg(long)]
        json: bool,
    },
    /// Send text to the wrapped command's stdin (Enter appended)
    ///
    /// In a PTY session the text is followed by what a terminal sends for
    /// Enter, a carriage return (`\r`): programs that read lines get it as a
    /// line feed (the PTY translates it), and full-screen TUIs and Windows
    /// programs (run from WSL) read it as Enter. A `--no-tty` session gets a
    /// line feed (`\n`).
    ///
    /// `--eof` sends no text and ends the command's input instead, after any
    /// input already queued: a `--no-tty` session's stdin is closed (the
    /// command reads end-of-file, and later sends fail); a PTY session gets
    /// the terminal's end-of-file character (normally Ctrl-D, after a newline
    /// when the last line has none) and stays open.
    #[command(alias = "type")]
    Send {
        #[command(flatten)]
        sel: SessionSel,
        /// Text to send (may start with `-`)
        #[arg(allow_hyphen_values = true, required_unless_present = "eof")]
        text: Option<String>,
        /// End the command's input (close a `--no-tty` session's stdin)
        /// instead of sending text
        #[arg(long, conflicts_with_all = ["text", "no_newline", "key"])]
        eof: bool,
        /// Don't append the trailing Enter
        #[arg(short = 'n', long = "no-newline")]
        no_newline: bool,
        /// Emit JSON `{sent, offset}`. `offset` is the raw-log byte position
        /// just before the input was injected — pass it to `expect --since`
        /// to wait for the response race-free. With `--key`, also
        /// `duplicate`, and failures print `{error, written}` (`written`
        /// is `maybe` or `none`; see docs/concepts.md).
        #[arg(long)]
        json: bool,
        /// Idempotency key (1 to 256 bytes): a repeat of the key writes
        /// nothing and reports the first send's outcome (success, or a
        /// failure after part of the text may have been written) as a
        /// duplicate, so a send whose answer was lost can be retried. A
        /// failure that wrote nothing is not recorded. The worker keeps the
        /// last 1024 keys in memory
        #[arg(long, value_name = "KEY", value_parser = parse_send_key)]
        key: Option<String>,
    },
    /// Send named keys to the wrapped command (Enter, Tab, Esc, Up, Down,
    /// Left, Right, Home, End, PageUp, PageDown, Delete, Backspace, Space,
    /// F1-F12, or `C-x` for Ctrl combinations)
    Key {
        #[command(flatten)]
        sel: SessionSel,
        /// One or more key names, applied in order
        #[arg(required = true, num_args = 1.., value_name = "KEY")]
        keys: Vec<String>,
        /// Emit JSON `{sent, offset}`. `offset` is the raw-log byte position
        /// just before the keys were injected — pass it to `expect --since`.
        #[arg(long)]
        json: bool,
    },
    /// Block until a regex appears in the output (expect-style)
    ///
    /// Don't `expect` the text you just `send`: a PTY echoes input back, so the
    /// raw stream contains your own keystrokes — wait for the program's *reply*
    /// marker, not what you typed. By default the whole log is scanned, so an
    /// already-printed marker still matches; use `--since`/`--from-now` to wait
    /// for a specific new response race-free. A stream match must fit in the
    /// last 1 MiB of scanned output, extended back to the start of its first
    /// line (lines up to 64 MiB).
    ///
    /// Exits 0 on a match, 124 on timeout, and 1 if the session ends (or its
    /// worker dies) first.
    Expect {
        #[command(flatten)]
        sel: SessionSel,
        /// Regex to wait for (may start with `-`, e.g. `--More--`)
        #[arg(value_name = "REGEX", allow_hyphen_values = true)]
        pattern: String,
        /// Give up after this long; exits 124. Defaults to 30s so a missing
        /// marker can't hang an agent forever; pass `0`/`none` to wait
        /// indefinitely (e.g. 30s, 2m).
        #[arg(long, value_name = "DUR", default_value = "30s")]
        timeout: String,
        /// Start scanning from this raw-log byte offset. Capture it from
        /// `send`/`key --json` (`offset`) or `status --json` (`output_bytes`)
        /// BEFORE the action that triggers the output, to wait for that
        /// specific response race-free.
        #[arg(long, value_name = "BYTES")]
        since: Option<u64>,
        /// Only match output produced from now on (ignore the existing log).
        /// Default scans the whole log, so an already-printed marker matches.
        #[arg(long = "from-now", conflicts_with = "since")]
        from_now: bool,
        /// Match against raw output including ANSI escapes (default: stripped)
        #[arg(long)]
        raw: bool,
        /// Match against the RENDERED screen (the virtual-terminal grid)
        /// instead of the raw output stream. Use this for full-screen TUIs
        /// that redraw in place (menus, pickers), where the text you see on
        /// screen never appears as a contiguous run in the byte stream.
        /// Matches the whole current screen each poll, so the stream options
        /// `--since`, `--from-now` and `--raw` don't apply.
        #[arg(long, conflicts_with_all = ["since", "from_now", "raw"])]
        screen: bool,
        /// Emit JSON `{matched, offset}` instead of the matched text.
        /// `offset` is the raw-log position up to which output had been read
        /// when the match was found: at or after the end of the match, not
        /// exactly there. A later marker read in the same chunk lies before
        /// it, so to wait for a *next* response, take `send --json`'s
        /// `offset` instead. `--screen` matches have no `offset`.
        #[arg(long)]
        json: bool,
    },
    /// Block until the output has been quiet for a while (settled)
    ///
    /// Measures output *volume*: a spinner or progress bar that keeps redrawing
    /// never settles. For those, poll `screenshot --format json`'s `screen_hash`
    /// instead (stable until the on-screen text changes).
    #[command(name = "wait-idle")]
    WaitIdle {
        #[command(flatten)]
        sel: SessionSel,
        /// Required quiet period (e.g. 500ms, 2s)
        #[arg(long, default_value = "500ms", value_name = "DUR")]
        settle: String,
        /// Give up after this long; exits 124. Defaults to 30s; pass
        /// `0`/`none` to wait indefinitely.
        #[arg(long, value_name = "DUR", default_value = "30s")]
        timeout: String,
    },
    /// Resize the wrapped command's terminal
    Resize {
        #[command(flatten)]
        sel: SessionSel,
        /// New size as COLSxROWS (e.g. 120x40)
        #[arg(value_name = "COLSxROWS")]
        size: String,
        /// Emit a JSON result instead of a human message
        #[arg(long)]
        json: bool,
    },
    /// Flag a session for human attention, with an optional note
    Flag {
        #[command(flatten)]
        sel: SessionSel,
        /// Note explaining why attention is needed
        #[arg(value_name = "MESSAGE")]
        message: Option<String>,
        /// Emit a JSON result instead of a human message
        #[arg(long)]
        json: bool,
    },
    /// Clear a session's attention flag
    Unflag {
        #[command(flatten)]
        sel: SessionSel,
        /// Emit a JSON result instead of a human message
        #[arg(long)]
        json: bool,
    },
    /// Change or remove the recorded parent without restarting the session
    Parent {
        #[command(flatten)]
        sel: SessionSel,
        /// Running parent session, on this host or another babysit host. Its
        /// ancestors, wherever they are, must not lead back to the session
        #[arg(
            value_name = "ID",
            required_unless_present = "clear",
            conflicts_with = "clear"
        )]
        parent: Option<String>,
        /// Remove the parent instead: the session becomes top-level (as
        /// `run --no-parent`)
        #[arg(long)]
        clear: bool,
        /// Emit a JSON result instead of a human message
        #[arg(long)]
        json: bool,
    },
    /// Set or clear a session's human-readable title (shown by `ls` instead
    /// of the command, and as `title` in `list --json` and `events`)
    Title {
        #[command(flatten)]
        sel: SessionSel,
        /// New title. Control characters become spaces, whitespace runs
        /// collapse, and it is cut to 200 characters; must not be empty
        #[arg(
            value_name = "TEXT",
            required_unless_present = "clear",
            conflicts_with = "clear"
        )]
        text: Option<String>,
        /// Remove the title instead of setting one
        #[arg(long)]
        clear: bool,
        /// Emit a JSON result instead of a human message
        #[arg(long)]
        json: bool,
    },
    /// Report what a session's program is doing: `busy` or `idle` (shown as
    /// `activity` in `list --json` and `events` while the session is live)
    ///
    /// babysit stores the value without interpreting it; the program itself
    /// sets it (pi-babysit does for every pi under babysit).
    Activity {
        #[command(flatten)]
        sel: SessionSel,
        /// New activity
        #[arg(
            value_name = "ACTIVITY",
            required_unless_present = "clear",
            conflicts_with = "clear"
        )]
        activity: Option<crate::session::Activity>,
        /// Remove the activity instead of setting one
        #[arg(long)]
        clear: bool,
        /// Emit a JSON result instead of a human message
        #[arg(long)]
        json: bool,
    },
    /// Attach your terminal to a session (detach with Ctrl-\ Ctrl-\)
    ///
    /// The detach hotkey is read only from a terminal: piped stdin is
    /// forwarded byte for byte. Only a client whose stdout is a terminal
    /// gives the session its size. With `--host`, `-s` is required
    /// (`$BABYSIT_SESSION_ID` names a local session).
    #[command(alias = "a")]
    Attach {
        #[command(flatten)]
        sel: SessionSel,
        /// With --host: return if the connection to the remote host drops
        /// instead of reconnecting (a local attach has nothing to reconnect)
        #[arg(long)]
        no_reconnect: bool,
        /// Stream output from this raw-log byte offset on instead of replaying
        /// the backlog (offsets: `status --json` `output_bytes`, `send --json`
        /// `offset`). Suits programs speaking a line protocol over stdio
        #[arg(long, value_name = "BYTES", conflicts_with = "from_now")]
        since: Option<u64>,
        /// Stream only output produced after attaching (no backlog replay)
        #[arg(long)]
        from_now: bool,
    },
    /// Detach any terminal currently attached to a session
    Detach {
        #[command(flatten)]
        sel: SessionSel,
        /// Emit a JSON result instead of a human message
        #[arg(long)]
        json: bool,
    },
    /// Delete sessions whose wrapped command has finished or whose owner died
    ///
    /// Also removes the files `put` received for each deleted session
    /// (`~/.babysit/uploads/<id>`). A session whose directory was deleted
    /// but whose uploads could not be removed is reported with both
    /// `"deleted": true` and an `"error"` in `--json`, and makes prune fail
    /// like a session that could not be deleted.
    Prune {
        #[command(flatten)]
        ns: NamespaceSel,
        /// Only sessions whose last state change is at least this old
        /// (e.g. 3d, 12h). Applies to finished and dead sessions alike.
        #[arg(long = "older-than", value_name = "DUR")]
        older_than: Option<String>,
        /// Print what would be deleted, but don't delete
        #[arg(long)]
        dry_run: bool,
        /// Emit the deleted/would-delete sessions as JSON
        #[arg(long)]
        json: bool,
    },
    /// Self-update to the latest version
    Upgrade,
    /// Run the tailnet gateway so other hosts can use `--host ts://<this host>`
    /// (foreground; `serve install` runs it as a user service)
    Serve {
        /// Tailnet node name suffix (default: the short hostname); the node is
        /// named `babysit-<name>`. With `install`, the service runs with it
        /// (a later `install` without it keeps the installed name)
        #[arg(long, value_name = "NAME", global = true)]
        hostname: Option<String>,
        #[command(subcommand)]
        action: Option<ServeAction>,
    },
    /// Tailnet node state of the local `babysit serve`
    Tailnet {
        #[command(subcommand)]
        action: TailnetAction,
    },
    /// Install the agent integrations shipped with this binary (the pi
    /// extension and the Claude Code plugin)
    Plugin {
        #[command(subcommand)]
        action: PluginAction,
    },
    /// Internal: the Claude Code plugin's runtime (its MCP server and hooks)
    #[command(name = "claude", hide = true)]
    Claude {
        #[command(subcommand)]
        action: ClaudeAction,
    },
    /// Alias of `babysit plugin ... pi`
    #[command(hide = true)]
    Pi {
        #[command(subcommand)]
        action: PiAction,
    },
    /// Print shell integration (completions) to eval from your shell rc,
    /// e.g. `eval "$(babysit config zsh)"`.
    Config {
        /// Shell to emit integration for
        #[arg(value_enum)]
        shell: Shell,
    },
}

#[derive(Subcommand, Debug)]
pub enum ServeAction {
    /// Install and start `babysit serve` as a user service (systemd/launchd)
    Install,
    /// Stop and remove the user service
    Uninstall,
    /// Show whether the service is installed and the node's state
    Status,
}

impl ServeAction {
    /// The subcommand name, for messages.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Uninstall => "uninstall",
            Self::Status => "status",
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum PluginAction {
    /// Write the plugin to ~/.babysit/<pi|claude> and register it with the
    /// agent (`pi install <dir>`; `claude plugin marketplace add <dir>` and
    /// `claude plugin install babysit@babysit`)
    Install {
        #[arg(value_enum)]
        integration: crate::plugin::Integration,
        /// Only rewrite the files; leave the agent's settings alone
        #[arg(long = "files-only")]
        files_only: bool,
        /// Emit a JSON result instead of a human message
        #[arg(long)]
        json: bool,
    },
    /// Unregister the plugin from the agent and delete its directory
    Uninstall {
        #[arg(value_enum)]
        integration: crate::plugin::Integration,
        /// Emit a JSON result instead of a human message
        #[arg(long)]
        json: bool,
    },
    /// Print the plugin directory
    Path {
        #[arg(value_enum)]
        integration: crate::plugin::Integration,
    },
    /// List the integrations: installed or not, version, directory
    List {
        /// Emit JSON instead of a table
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum ClaudeAction {
    /// The plugin's stdio MCP server (the babysit tools)
    Mcp {
        /// The plugin's directory (`${CLAUDE_PLUGIN_ROOT}`)
        #[arg(long = "plugin-root", value_name = "DIR")]
        plugin_root: Option<std::path::PathBuf>,
    },
    /// One hook event, with the hook input on stdin
    Hook { event: String },
    /// The session band's rows, as JSON (the plugin's hooks module)
    Widget,
    /// An agent's idle-reap timer
    Reap {
        dir: std::path::PathBuf,
        pid: i32,
        ms: i64,
        token: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum PiAction {
    /// Write the extension to ~/.babysit/pi and register it with pi
    /// (`pi install <dir>`), removing the old npm package entry
    Install {
        /// Only rewrite the files; leave pi's settings alone
        #[arg(long = "files-only")]
        files_only: bool,
        /// Emit a JSON result instead of a human message
        #[arg(long)]
        json: bool,
    },
    /// Unregister the extension from pi and delete ~/.babysit/pi
    Uninstall {
        /// Emit a JSON result instead of a human message
        #[arg(long)]
        json: bool,
    },
    /// Print the extension directory
    Path,
}

#[derive(Subcommand, Debug)]
pub enum TailnetAction {
    /// Show the node name, login state, and tailnet address
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Print the login URL and wait until the node joins the tailnet
    Login,
}

fn parse_send_key(raw: &str) -> Result<String, String> {
    crate::send_keys::validate(raw)?;
    Ok(raw.to_owned())
}

fn parse_env(raw: &str) -> Result<(String, String), String> {
    let (name, value) = raw.split_once('=').ok_or("expected NAME=VALUE")?;
    if name.is_empty() || name.as_bytes().contains(&0) || value.as_bytes().contains(&0) {
        return Err("invalid environment assignment".into());
    }
    Ok((name.into(), value.into()))
}

#[derive(ValueEnum, Debug, Clone, Copy)]
pub enum Shell {
    Zsh,
    Bash,
}

/// Screenshot rendering format.
#[derive(ValueEnum, Serialize, Deserialize, Debug, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum ShotFormat {
    /// Plain text grid, no escapes — cheapest for an LLM to read.
    Plain,
    /// Text with ANSI/SGR color escapes preserved (visual fidelity).
    Ansi,
    /// Structured JSON: size, cursor, and per-cell text + colors/attributes.
    Json,
}

#[cfg(test)]
mod tests {
    use super::{Cli, Command};
    use clap::Parser;

    fn parse(args: &[&str]) -> Result<Command, clap::Error> {
        Cli::try_parse_from(std::iter::once("babysit").chain(args.iter().copied()))
            .map(|cli| cli.command)
    }

    #[test]
    fn conflicting_reader_flags_are_rejected() {
        for args in [
            &["log", "-s", "x", "--tail", "5", "--since", "0"][..],
            &["log", "-s", "x", "--follow", "--json"],
            &["expect", "-s", "x", "--since", "0", "--from-now", "re"],
            &["expect", "-s", "x", "--screen", "--since", "0", "re"],
            &["expect", "-s", "x", "--screen", "--from-now", "re"],
            &["expect", "-s", "x", "--screen", "--raw", "re"],
        ] {
            assert!(parse(args).is_err(), "{args:?} was accepted");
        }
        for args in [
            &["log", "-s", "x", "--follow", "--tail", "5"][..],
            &["log", "-s", "x", "--since", "0", "--json"],
            &["expect", "-s", "x", "--screen", "--json", "re"],
            &["expect", "-s", "x", "--since", "3", "--raw", "re"],
        ] {
            parse(args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
        }
    }

    #[test]
    fn no_parent_conflicts_with_parent() {
        assert!(parse(&["run", "--no-parent", "--parent=p", "--", "true"]).is_err());
        let run = |args: &[&str]| match parse(args).unwrap() {
            Command::Run {
                parent, no_parent, ..
            } => (parent, no_parent),
            other => panic!("{other:?}"),
        };
        assert_eq!(run(&["run", "--no-parent", "--", "true"]), (None, true));
        assert_eq!(
            run(&["run", "--parent=p", "--", "true"]),
            (Some("p".into()), false)
        );
    }

    #[test]
    fn parent_takes_an_id_or_clear() {
        assert!(parse(&["parent", "-s", "c"]).is_err());
        assert!(parse(&["parent", "-s", "c", "--clear", "p"]).is_err());
        let parent = |args: &[&str]| match parse(args).unwrap() {
            Command::Parent { parent, clear, .. } => (parent, clear),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            parent(&["parent", "-s", "c", "p"]),
            (Some("p".into()), false)
        );
        assert_eq!(parent(&["parent", "-s", "c", "--clear"]), (None, true));
    }

    #[test]
    fn send_text_and_expect_regex_may_start_with_a_hyphen() {
        let send = |args: &[&str]| match parse(args).unwrap() {
            Command::Send {
                text,
                no_newline,
                json,
                sel,
                key: None,
                eof: false,
            } => (text.unwrap(), no_newline, json, sel.session),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            send(&["send", "-s", "x", "-y"]),
            ("-y".into(), false, false, Some("x".into()))
        );
        assert_eq!(
            send(&["send", "-s", "x", "--json", "-n", "--More--"]),
            ("--More--".into(), true, true, Some("x".into()))
        );
        assert_eq!(
            send(&["send", "--json", "-s", "x", "hello"]),
            ("hello".into(), false, true, Some("x".into()))
        );
        let expect = |args: &[&str]| match parse(args).unwrap() {
            Command::Expect { pattern, json, .. } => (pattern, json),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            expect(&["expect", "-s", "x", "--json", "--More--"]),
            ("--More--".into(), true)
        );
        assert_eq!(
            expect(&["expect", "-s", "x", "--timeout", "5s", "-->"]),
            ("-->".into(), false)
        );
    }

    #[test]
    fn send_eof_takes_no_text() {
        match parse(&["send", "-s", "x", "--eof", "--json"]).unwrap() {
            Command::Send {
                eof: true,
                text: None,
                json: true,
                ..
            } => {}
            other => panic!("{other:?}"),
        }
        for args in [
            &["send", "-s", "x", "--eof", "hi"][..],
            &["send", "-s", "x", "--eof", "-n"],
            &["send", "-s", "x", "--eof", "--key", "k"],
            &["send", "-s", "x"],
        ] {
            assert!(parse(args).is_err(), "{args:?} was accepted");
        }
    }

    #[test]
    fn send_takes_a_bounded_non_empty_key() {
        let key = |args: &[&str]| match parse(args).unwrap() {
            Command::Send { text, key, .. } => (text.unwrap(), key),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            key(&["send", "-s", "x", "--key", "k1", "hello"]),
            ("hello".into(), Some("k1".into()))
        );
        assert_eq!(
            key(&["send", "-s", "x", "--key=-k", "--", "-y"]),
            ("-y".into(), Some("-k".into()))
        );
        assert_eq!(key(&["send", "-s", "x", "hello"]), ("hello".into(), None));
        let long = "k".repeat(257);
        for args in [
            &["send", "-s", "x", "--key=", "hello"][..],
            &["send", "-s", "x", "--key", &long, "hello"],
        ] {
            assert!(parse(args).is_err(), "{args:?} was accepted");
        }
        parse(&["send", "-s", "x", "--key", &"k".repeat(256), "hello"]).unwrap();
    }

    #[test]
    fn put_takes_the_session_like_every_session_command() {
        match parse(&["put", "a.txt"]).unwrap() {
            Command::Put { sel, name } => {
                assert_eq!((sel.session, name.as_str()), (None, "a.txt"));
            }
            other => panic!("{other:?}"),
        }
    }
}
