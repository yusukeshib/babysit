//! Control plane: a Unix domain socket per session that accepts JSON
//! requests and lets external callers (the `babysit` subcommands, plus the
//! sidecar agent) inspect and operate on the wrapped command.
//!
//! Wire protocol: one request per connection, newline-delimited JSON for
//! both directions:
//!
//! ```text
//! →  {"op":"status"}
//! ←  {"ok":true,"data":{...}}
//! ```
//!
//! The connection closes after the response.

use crate::attach::{
    self, C_END_INPUT, C_INPUT, C_RESIZE, S_DETACHED, S_ERROR, S_EXIT, S_OUTPUT, S_OUTPUT_OFFSET,
    S_READY,
};
use crate::pane::{
    ExitInfo, InputError, MemoryRead, OutputChunk, OutputHub, OutputReceiver, Pane, Received,
};
use crate::paths::Babysit;
use crate::send_keys::{self, Claim, Outcome, SendKeys};
use crate::session;
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, Notify, mpsc, oneshot, watch};

/// Operations a client can request via the control socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Read the current status (state, exit code, …) of the wrapped command.
    Status,
    /// Read the output log. `tail` returns only the last N lines; `raw`
    /// preserves ANSI escapes (otherwise they're stripped).
    Log {
        #[serde(default)]
        tail: Option<usize>,
        #[serde(default)]
        raw: bool,
    },
    /// Render the current visible screen (virtual terminal grid).
    Screenshot {
        format: crate::cli::ShotFormat,
        #[serde(default)]
        trim: bool,
    },
    /// Send text to the wrapped command's stdin. A trailing Enter (see
    /// [`crate::pane::Pane::enter`]) is appended unless `newline` is false
    /// (default true, for back-compat with older clients that omit the
    /// field).
    Send {
        text: String,
        #[serde(default = "default_true")]
        newline: bool,
    },
    /// `Send` with an idempotency key: a repeat of the key writes nothing and
    /// gets the first request's outcome. A separate op rather than a field of
    /// `Send`, because a worker that predates keys ignores unknown fields and
    /// would write without deduplicating; it rejects an unknown op before
    /// writing anything.
    SendKeyed {
        text: String,
        newline: bool,
        key: String,
    },
    /// End the command's input after any input already queued (see
    /// [`crate::pane::Pane::end_input`]): a `--no-tty` session's stdin is
    /// closed; a PTY session gets the terminal's end-of-file character.
    EndInput,
    /// Resize the PTY (and the virtual terminal) to the given dimensions.
    Resize { cols: u16, rows: u16 },
    /// Restart the wrapped command (kill + respawn with the same argv).
    Restart,
    /// Terminate the wrapped command's process group (SIGHUP, then SIGKILL).
    Kill,
    /// Attach this connection to the live PTY: stream output and accept
    /// input/resize frames. Upgrades the connection to the frame protocol.
    Attach {
        #[serde(default)]
        cols: u16,
        #[serde(default)]
        rows: u16,
        /// Raw output byte offset to resume from.
        #[serde(default)]
        since: Option<u64>,
        /// Attach stream protocol. Version 1 adds offset-bearing output frames.
        #[serde(default)]
        protocol: u8,
    },
    /// Detach any currently-attached clients, leaving the command running.
    Detach,
    /// Raw output from `since`, at most `max` bytes (capped at
    /// [`READ_OUTPUT_MAX`]), from the worker's memory: for a reader that has
    /// read the log to its end while the log writer is behind (a full or
    /// stalled disk). Answers `{"end": N}` with the output end and either
    /// `"hex"` (the bytes, hex-encoded; empty at the end), `"lost_until"` (the
    /// output from `since` to there was lost, a hole in the log) or
    /// `"on_disk": true` (read the log instead).
    ReadOutput { since: u64, max: usize },
}

/// The most a [`Request::ReadOutput`] answers with.
pub const READ_OUTPUT_MAX: usize = 1 << 20;

fn default_true() -> bool {
    true
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub data: serde_json::Value,
}

impl Response {
    pub fn ok(data: serde_json::Value) -> Self {
        Self {
            ok: true,
            error: None,
            data,
        }
    }
    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(msg.into()),
            data: serde_json::Value::Null,
        }
    }
}

/// Message from the control loop to the main loop, for actions that need
/// coordinated lifecycle changes. Both carry a reply, sent once the action is
/// done or has failed; Kill also carries a flush acknowledgement so the worker
/// stays alive until the client has received the response.
pub enum LoopMessage {
    Restart {
        reply: oneshot::Sender<std::result::Result<serde_json::Value, String>>,
    },
    Kill {
        reply: oneshot::Sender<std::result::Result<serde_json::Value, String>>,
        response_flushed: oneshot::Receiver<()>,
    },
}

/// Shared handle that the control socket task reads from. Includes a
/// `Mutex<Arc<Pane>>` so it can always see the current command pane,
/// even after a restart swaps it.
#[derive(Clone)]
pub struct Handle {
    /// The context this session lives in (its state root), so the control loop
    /// resolves paths without consulting the environment.
    pub bs: Babysit,
    pub session_id: String,
    pub cmd_pane: Arc<Mutex<Arc<Pane>>>,
    pub action_tx: mpsc::UnboundedSender<LoopMessage>,
    /// Live PTY output fan-out for attached clients (survives restarts).
    pub hub: Arc<OutputHub>,
    /// Set once when the session ends; carries the final exit info so
    /// attached clients can be told the exit code.
    pub exit_rx: watch::Receiver<Option<ExitInfo>>,
    /// Bumped to force-detach all currently-attached clients.
    pub detach_tx: Arc<watch::Sender<u64>>,
    /// Count of currently-attached clients and in-flight requests, so shutdown
    /// can wait for them to drain the final output + exit frame (or their
    /// response) before the worker exits.
    pub attached: Arc<AtomicUsize>,
    /// Optional shell command the live output is piped through per attached
    /// client (e.g. a JSONL→human formatter). `None` streams raw bytes. The
    /// recorded log and vt100 screenshot always stay raw regardless.
    pub view_cmd: Option<String>,
    /// Outcomes of `send --key` requests (survive restarts).
    send_keys: Arc<SendKeys>,
}

impl Handle {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        bs: Babysit,
        session_id: String,
        cmd_pane: Arc<Pane>,
        action_tx: mpsc::UnboundedSender<LoopMessage>,
        hub: Arc<OutputHub>,
        exit_rx: watch::Receiver<Option<ExitInfo>>,
        detach_tx: Arc<watch::Sender<u64>>,
        attached: Arc<AtomicUsize>,
        view_cmd: Option<String>,
    ) -> Self {
        Self {
            bs,
            session_id,
            cmd_pane: Arc::new(Mutex::new(cmd_pane)),
            action_tx,
            hub,
            exit_rx,
            detach_tx,
            attached,
            view_cmd,
            send_keys: Arc::default(),
        }
    }

    pub async fn replace_cmd_pane(&self, new_pane: Arc<Pane>) {
        let mut g = self.cmd_pane.lock().await;
        *g = new_pane;
    }
}

/// Bind a control socket and spawn a task that serves requests forever.
/// The task is detached; on shutdown the caller should call `cleanup()`.
pub async fn serve(handle: Handle) -> Result<()> {
    let path = handle.bs.control_socket_path(&handle.session_id);
    // On a full disk the sockets directory may refuse a new socket: bind in
    // the memory-backed spill directory instead, where clients look too.
    let listener = match bind_control_socket(&path).await {
        Ok(listener) => listener,
        Err(error) => match handle.bs.spill_control_socket_path(&handle.session_id) {
            Some(spill) => bind_control_socket(&spill).await.map_err(|_| error)?,
            None => return Err(error),
        },
    };
    spawn_listener(listener, handle.clone());
    spawn_capture_watcher(handle.clone());

    // Best-effort reverse compatibility: when the legacy path fits, bind it as
    // well so a pre-upgrade client can still control this new worker. A path
    // length failure is expected for the exact sessions this layout fixes.
    let legacy = handle.bs.legacy_control_socket_path(&handle.session_id);
    let _ = tokio::fs::remove_file(&legacy).await;
    if let Ok(listener) = UnixListener::bind(&legacy) {
        if secure_socket(&legacy).is_ok() {
            spawn_listener(listener, handle);
        } else {
            drop(listener);
            let _ = std::fs::remove_file(&legacy);
        }
    }
    Ok(())
}

/// `bytes` as lowercase hex.
pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 15) as usize] as char);
    }
    out
}

/// The bytes of [`hex`] text; `None` if it is not hex.
pub(crate) fn unhex(text: &str) -> Option<Vec<u8>> {
    let text = text.as_bytes();
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    text.chunks(2)
        .map(|pair| Some(digit(pair[0])? << 4 | digit(pair[1])?))
        .collect()
}

/// Bind a private control socket at `path` (`<user dir>/<root>/<id>`),
/// creating its directories.
async fn bind_control_socket(path: &std::path::Path) -> Result<UnixListener> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("control socket has no parent: {}", path.display()))?;
    let user_dir = parent.parent().ok_or_else(|| {
        anyhow!(
            "control socket directory has no parent: {}",
            parent.display()
        )
    })?;
    // The per-root directory is removed by `cleanup` once its last socket is
    // gone, so a sibling worker of the same root can delete it between our
    // mkdir and bind. Recreate it and retry in that case.
    let mut attempt = 0;
    let listener = loop {
        ensure_private_dir(user_dir)?;
        ensure_private_dir(parent)?;
        // If a stale socket exists from a prior run with the same id, remove it.
        let _ = tokio::fs::remove_file(path).await;
        match UnixListener::bind(path) {
            Ok(listener) => break listener,
            Err(error) if error.kind() == ErrorKind::NotFound && attempt < 10 => attempt += 1,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("binding control socket at {}", path.display()));
            }
        }
    };
    secure_socket(path)?;
    Ok(listener)
}

/// Record problems with output capture as the session's note, so a log that
/// is missing output is never silent: `status`, `list` and `events` report it.
/// Once capture recovers (the log is exact again), the note this watcher
/// wrote is cleared, unless something else replaced it in the meantime.
fn spawn_capture_watcher(handle: Handle) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut written: Option<String> = None;
        loop {
            handle.hub.capture_changed().await;
            match handle.hub.capture_problem() {
                Some(problem) => {
                    let note = format!("babysit: {problem}");
                    if session::write_note(&handle.bs, &handle.session_id, &note)
                        .await
                        .is_ok()
                    {
                        written = Some(note);
                    }
                }
                None => {
                    if let Some(note) = written.take()
                        && session::read_note(&handle.bs, &handle.session_id).await == Some(note)
                    {
                        let _ = session::clear_note(&handle.bs, &handle.session_id).await;
                    }
                }
            }
        }
    })
}

/// Create `path` as a private directory (0700, owned by the effective user,
/// not a symlink), or verify and re-secure an existing one.
///
/// Missing ancestors are created too, each with mode 0700, so a directory
/// under a state root that does not exist yet (a fresh host's `~/.babysit`)
/// can be created. Ancestors that already exist are left untouched; only
/// `path` itself is checked and secured.
pub(crate) fn ensure_private_dir(path: &Path) -> Result<()> {
    match std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
    {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("creating private directory {}", path.display()));
        }
    }
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("inspecting private directory {}", path.display()))?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        anyhow::bail!(
            "private directory is not a real directory: {}",
            path.display()
        );
    }
    let expected_uid = nix::unistd::Uid::effective().as_raw();
    if metadata.uid() != expected_uid {
        anyhow::bail!(
            "private directory {} is owned by uid {}, expected {}",
            path.display(),
            metadata.uid(),
            expected_uid
        );
    }
    let mut permissions = metadata.permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(path, permissions)
        .with_context(|| format!("securing private directory {}", path.display()))?;
    Ok(())
}

pub(crate) fn secure_socket(path: &Path) -> Result<()> {
    let mut permissions = std::fs::metadata(path)
        .with_context(|| {
            format!(
                "inspecting control socket permissions at {}",
                path.display()
            )
        })?
        .permissions();
    permissions.set_mode(0o600);
    std::fs::set_permissions(path, permissions)
        .with_context(|| format!("securing control socket at {}", path.display()))
}

/// How long a connection may take to send its request line before it is
/// dropped, so a client that never sends one does not hold a descriptor.
const REQUEST_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long `send` waits for the command to take its input.
const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a keyed send waits, in all, for other sends of the same key to
/// finish before it gives up without writing. One owner's send takes at
/// most [`SEND_TIMEOUT`] plus a little bookkeeping, so this lets a repeat
/// wait out the send it duplicates.
const KEYED_WAIT: std::time::Duration = std::time::Duration::from_secs(7);

/// The longest request line the worker reads (64 MiB, newline included), far
/// above the largest `send` the CLI can make (an argument is limited by the
/// OS to well below that). A connection whose line is longer is closed
/// without a response; clients refuse such a request before sending it
/// ([`Request::to_line`]).
pub(crate) const MAX_REQUEST_LINE: u64 = 64 << 20;

/// The largest frame payload an attached client may send (1 MiB). Clients
/// send input in small reads (a few KiB); a larger header means a broken or
/// misaligned peer, whose connection is closed instead of allocating it.
const MAX_CLIENT_FRAME: usize = 1 << 20;

/// Safety bound for the main loop's answer to `kill` and `restart`. Every
/// lifecycle action the loop takes is bounded by itself (stopping a command
/// takes at most about 5 seconds), so this is only reached if several are
/// queued or the worker is wedged; it is not a timing assumption.
const LIFECYCLE_REPLY_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

/// Extra time a client allows beyond the worker's own bounds for a reply: the
/// worker's scheduling, disk I/O and the connection.
const REPLY_MARGIN: std::time::Duration = std::time::Duration::from_secs(10);

/// A request line longer than [`MAX_REQUEST_LINE`]: the client refused to
/// send it, so the worker got nothing.
#[derive(Debug)]
pub struct RequestTooLarge {
    pub bytes: usize,
}

impl std::fmt::Display for RequestTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the request is {} bytes, over the {} MiB limit of a control request \
             (JSON-encoded); nothing was sent",
            self.bytes,
            MAX_REQUEST_LINE >> 20
        )
    }
}

impl std::error::Error for RequestTooLarge {}

impl Request {
    /// The line a client sends for this request: its JSON and a newline.
    /// Fails with [`RequestTooLarge`] if the worker would refuse it as longer
    /// than [`MAX_REQUEST_LINE`], so the client can tell that nothing was
    /// sent instead of seeing the connection closed.
    pub fn to_line(&self) -> Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec(self)?;
        bytes.push(b'\n');
        if bytes.len() as u64 > MAX_REQUEST_LINE {
            return Err(RequestTooLarge { bytes: bytes.len() }.into());
        }
        Ok(bytes)
    }

    /// How long a client waits for the worker's answer to this one-shot
    /// request (writing it and reading the reply) before giving up: the
    /// worker's own bound for the request plus [`REPLY_MARGIN`]. A worker that
    /// is stopped or wedged therefore never hangs the client. Kill and
    /// restart wait longest, so the worker answers them first.
    pub fn reply_timeout(&self) -> std::time::Duration {
        match self {
            Request::Kill | Request::Restart => LIFECYCLE_REPLY_BOUND + FINISH_WAIT + REPLY_MARGIN,
            Request::Send { .. } | Request::EndInput => SEND_TIMEOUT + REPLY_MARGIN,
            // At most `KEYED_WAIT` behind other sends of the same key, then
            // its own send.
            Request::SendKeyed { .. } => KEYED_WAIT + SEND_TIMEOUT + REPLY_MARGIN,
            // No client sends `Log` or `Attach` as a one-shot request: `log`
            // reads the file, and an attach switches to frames. These arms
            // only keep the match exhaustive.
            Request::Log { .. } => REPLY_MARGIN * 6,
            Request::Attach { .. } => REPLY_MARGIN,
            Request::Status
            | Request::ReadOutput { .. }
            | Request::Screenshot { .. }
            | Request::Resize { .. }
            | Request::Detach => REPLY_MARGIN,
        }
    }
}

fn spawn_listener(listener: UnixListener, handle: Handle) {
    tokio::spawn(async move {
        loop {
            let stream = match listener.accept().await {
                Ok((s, _)) => s,
                // Accept errors (EMFILE, ENFILE, ENOMEM, ECONNABORTED) are
                // transient: back off and keep serving the session.
                Err(_) => {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
            };
            let h = handle.clone();
            tokio::spawn(async move {
                let _ = handle_conn(stream, h).await;
            });
        }
    });
}

async fn handle_conn(stream: UnixStream, handle: Handle) -> Result<()> {
    let (rd, mut wr) = stream.into_split();
    let mut br = BufReader::new(rd);
    let mut line = String::new();
    // Bounded: a peer that never ends its line cannot grow it without limit.
    let mut limited = (&mut br).take(MAX_REQUEST_LINE);
    let read = limited.read_line(&mut line);
    let n = match tokio::time::timeout(REQUEST_READ_TIMEOUT, read).await {
        Ok(read) => read?,
        Err(_) => return Ok(()),
    };
    if n == 0 || (!line.ends_with('\n') && n as u64 >= MAX_REQUEST_LINE) {
        // Nothing, or more than any request: close the connection.
        return Ok(());
    }

    let req = match serde_json::from_str::<Request>(line.trim()) {
        Ok(req) => req,
        Err(e) => {
            let resp = Response::err(format!("invalid request: {e}"));
            let mut bytes = serde_json::to_vec(&resp)?;
            bytes.push(b'\n');
            wr.write_all(&bytes).await?;
            wr.flush().await?;
            return Ok(());
        }
    };

    // Attach upgrades the connection to the frame protocol; it never sends a
    // JSON response, so it's handled before the one-shot path. Keep the
    // buffered reader: a client may write its first input frames right behind
    // the hello line, and `read_line` can have pulled them into the buffer
    // already. `into_inner()` would silently drop that input.
    if let Request::Attach {
        cols,
        rows,
        since,
        protocol,
    } = req
    {
        return handle_attach(br, wr, handle, cols, rows, since, protocol).await;
    }

    // A request racing the end of the session must still get its response
    // before the worker exits.
    handle.attached.fetch_add(1, Ordering::SeqCst);
    let _in_flight = AttachedGuard(handle.attached.clone());
    let is_kill = matches!(req, Request::Kill);
    let (response_flushed_tx, response_flushed_rx) = oneshot::channel();
    let resp = match req {
        // Its failures carry data (whether the key recorded them).
        Request::SendKeyed { text, newline, key } => send_keyed(&handle, text, newline, &key).await,
        req => match dispatch(req, &handle, is_kill.then_some(response_flushed_rx)).await {
            Ok(data) => Response::ok(data),
            Err(e) => Response::err(format!("{e}")),
        },
    };

    let write_result = async {
        let mut bytes = serde_json::to_vec(&resp)?;
        bytes.push(b'\n');
        wr.write_all(&bytes).await?;
        wr.flush().await?;
        wr.shutdown().await?;
        Ok(())
    }
    .await;
    if is_kill {
        let _ = response_flushed_tx.send(());
    }
    write_result
}

async fn dispatch(
    req: Request,
    handle: &Handle,
    response_flushed: Option<oneshot::Receiver<()>>,
) -> Result<serde_json::Value> {
    match req {
        Request::Status => {
            let status = session::read_status(&handle.bs, &handle.session_id).await?;
            let mut obj = serde_json::to_value(status)?;
            // Augment with cheap-to-poll liveness metrics so an agent can tell
            // whether output advanced without re-fetching a screenshot/log.
            if let serde_json::Value::Object(map) = &mut obj {
                // The output end, not the log's length: the log may be
                // behind (a full disk), and offsets are offsets in the output.
                let output_bytes = handle.hub.output_end();
                let screen_seq = handle.cmd_pane.lock().await.clone().screen_seq();
                map.insert("output_bytes".into(), output_bytes.into());
                map.insert("screen_seq".into(), screen_seq.into());
            }
            Ok(obj)
        }
        Request::ReadOutput { since, max } => {
            let (read, end) = handle.hub.read_memory(since, max.min(READ_OUTPUT_MAX));
            Ok(match read {
                MemoryRead::Data(bytes) => serde_json::json!({ "end": end, "hex": hex(&bytes) }),
                MemoryRead::Lost { end: lost } => {
                    serde_json::json!({ "end": end, "lost_until": lost })
                }
                MemoryRead::OnDisk => serde_json::json!({ "end": end, "on_disk": true }),
            })
        }
        Request::Log { tail, raw } => {
            let path = handle.bs.output_log_path(&handle.session_id);
            read_log(&path, tail, raw).await
        }
        Request::Screenshot { format, trim } => {
            // The frame carries its `screen_seq`, so an agent can dedup
            // screenshots (skip re-rendering when it hasn't advanced).
            let pane = handle.cmd_pane.lock().await.clone();
            Ok(pane.screenshot(format, trim))
        }
        Request::Send { text, newline } => {
            let (sent, offset) = send_text(handle, text, newline).await?;
            Ok(serde_json::json!({ "sent": sent, "offset": offset }))
        }
        Request::SendKeyed { .. } => unreachable!("keyed sends are handled before dispatch"),
        Request::EndInput => {
            let pane = handle.cmd_pane.lock().await.clone();
            pane.end_input().await;
            Ok(serde_json::json!({ "eof": true }))
        }
        Request::Resize { cols, rows } => {
            resize_pane(handle, cols, rows).await;
            Ok(serde_json::json!({ "cols": cols, "rows": rows }))
        }
        Request::Kill => {
            let (reply_tx, reply_rx) = oneshot::channel();
            let queued = handle.action_tx.send(LoopMessage::Kill {
                reply: reply_tx,
                response_flushed: response_flushed
                    .expect("kill requests include a flush acknowledgement"),
            });
            if queued.is_err() {
                // The session is ending: the main loop takes no more
                // requests. Report how it finished.
                return race_error(handle, "kill", FINISH_WAIT).await;
            }

            // The main loop answers once the command is gone and the
            // terminal state is recorded; it may first finish a restart or
            // kill queued before this one. Only a wedged loop hits the bound.
            match tokio::time::timeout(LIFECYCLE_REPLY_BOUND, reply_rx).await {
                Ok(Ok(Ok(data))) => Ok(data),
                Ok(Ok(Err(error))) => Err(anyhow!(error)),
                Ok(Err(_)) => {
                    // The process can exit naturally while the kill request is
                    // racing the exit branch. Wait briefly for the terminal
                    // status write, but do not claim that this request killed it.
                    race_error(handle, "kill", FINISH_WAIT).await
                }
                Err(_) => race_error(handle, "kill", FINISH_WAIT)
                    .await
                    .context("timed out waiting for kill confirmation"),
            }
        }
        Request::Restart => {
            let (reply_tx, reply_rx) = oneshot::channel();
            if handle
                .action_tx
                .send(LoopMessage::Restart { reply: reply_tx })
                .is_err()
            {
                return race_error(handle, "restart", FINISH_WAIT).await;
            }
            // Stopping the old command can take a few seconds (SIGHUP, then
            // SIGKILL for a stubborn process group), and the loop may first
            // finish a lifecycle action queued before this one.
            match tokio::time::timeout(LIFECYCLE_REPLY_BOUND, reply_rx).await {
                Ok(Ok(Ok(data))) => Ok(data),
                Ok(Ok(Err(error))) => Err(anyhow!(error)),
                Ok(Err(_)) => race_error(handle, "restart", FINISH_WAIT).await,
                Err(_) => Err(anyhow!(
                    "timed out waiting for the restart; it may still happen"
                )),
            }
        }
        Request::Detach => {
            // Bump the generation so every attached client's writer wakes.
            let v = *handle.detach_tx.borrow();
            let _ = handle.detach_tx.send(v.wrapping_add(1));
            Ok(serde_json::json!({"detached": true}))
        }
        Request::Attach { .. } => unreachable!("attach handled before dispatch"),
    }
}

/// Write `text` (and its Enter) to the command's stdin; returns the bytes
/// sent and the raw-log offset just before them.
async fn send_text(
    handle: &Handle,
    text: String,
    newline: bool,
) -> std::result::Result<(usize, u64), InputError> {
    // Take the output end BEFORE injecting input: this is the race-free
    // offset to hand to `expect --since` so it scans only the output the
    // command produces in response. (Not the log's length: the log writer
    // may be behind.)
    let offset = handle.hub.output_end();
    let pane = handle.cmd_pane.lock().await.clone();
    // One write, so no other input lands between the text and its Enter;
    // report it only once the command has taken it.
    let mut bytes = text.into_bytes();
    if newline {
        bytes.push(pane.enter());
    }
    let sent = bytes.len();
    pane.send_input(bytes, SEND_TIMEOUT).await?;
    Ok((sent, offset))
}

/// `send --key`: send at most once per key. The outcome is recorded once any
/// byte may have been written, and a repeat of the key gets it back marked as
/// a duplicate instead of writing again. A failure that wrote nothing is not
/// recorded, so the key can be retried. Waits while another request with the
/// same key is sending, for at most [`KEYED_WAIT`] in all; after that it
/// fails without writing. So the worker answers within `KEYED_WAIT` plus one
/// [`SEND_TIMEOUT`], however many requests share the key.
async fn send_keyed(handle: &Handle, text: String, newline: bool, key: &str) -> Response {
    if let Err(error) = send_keys::validate(key) {
        return Response::err(error);
    }
    let wait_until = tokio::time::Instant::now() + KEYED_WAIT;
    loop {
        let claim = match handle.send_keys.claim(key) {
            Claim::Owner(claim) => claim,
            Claim::Recorded(outcome) => return keyed_response(outcome, true),
            Claim::InFlight(mut done) => {
                // Fails once the claimant recorded or released the key.
                if tokio::time::timeout_at(wait_until, done.changed())
                    .await
                    .is_err()
                {
                    return Response::err(format!(
                        "another send with key `{key}` was still in progress after {}s; \
                         nothing was written",
                        KEYED_WAIT.as_secs()
                    ));
                }
                continue;
            }
        };
        let outcome = match send_text(handle, text, newline).await {
            Ok((sent, offset)) => Outcome::Sent { sent, offset },
            Err(error) if error.may_have_written() => Outcome::Failed(error.to_string()),
            // Nothing was written: release the key (by dropping the claim).
            Err(error) => return Response::err(error.to_string()),
        };
        claim.record(outcome.clone());
        return keyed_response(outcome, false);
    }
}

/// The answer to a keyed send whose outcome the key recorded. A failure
/// carries `{"duplicate": …}` as its data, which tells the client that the
/// key recorded it (the input may have been partly written).
fn keyed_response(outcome: Outcome, duplicate: bool) -> Response {
    match outcome {
        Outcome::Sent { sent, offset } => Response::ok(serde_json::json!({
            "sent": sent,
            "offset": offset,
            "duplicate": duplicate,
        })),
        Outcome::Failed(error) => Response {
            ok: false,
            error: Some(error),
            data: serde_json::json!({ "duplicate": duplicate }),
        },
    }
}

/// How long a request that raced the end of the session waits for the
/// terminal state: the worker drains output (up to 500ms) and may have to stop
/// the command after a supervisor failure before recording it.
const FINISH_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// The answer to a lifecycle request (`kill`, `restart`) that the session's
/// end overtook.
pub(crate) fn finished_before(action: &str, state: session::State) -> String {
    format!("session finished before {action} request could be applied (state={state:?})")
}

async fn race_error(
    handle: &Handle,
    action: &str,
    timeout: std::time::Duration,
) -> Result<serde_json::Value> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let status = session::read_status(&handle.bs, &handle.session_id).await?;
        if status.state.is_terminal() {
            return Err(anyhow!(finished_before(action, status.state)));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!("{action} ended without a persisted terminal state"));
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// After `babysit detach`, how long a frame write already in progress may take
/// to finish (and then the DETACHED frame) before the client is dropped
/// without it. A client that stopped reading must not keep itself attached.
const DETACH_WRITE_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// After the session ends, how long a `--view-cmd` formatter gets to format
/// the remaining output before the client gets EXIT. It stays below the
/// worker's 2s shutdown wait for attached clients, so the client still gets
/// the EXIT frame from a live worker.
const VIEW_DRAIN_GRACE: std::time::Duration = std::time::Duration::from_millis(1500);

/// Formatted output chunks a `--view-cmd` client may have in flight. Past
/// this the formatter blocks on its stdout, so a slow client slows its
/// formatter instead of growing the worker's memory.
const VIEW_OUTPUT_QUEUE: usize = 16;

/// Why an attach stream stopped early.
enum Stop {
    /// `babysit detach` removed the client (the DETACHED frame is sent when
    /// the client still reads).
    Detached,
    /// The client is gone.
    Failed,
}

/// The write half of an attach connection. Every frame write also watches
/// for `babysit detach`, so a client whose socket stopped draining (a
/// suspended terminal, a stalled network bridge) can still be removed.
struct FrameWriter {
    wr: tokio::net::unix::OwnedWriteHalf,
    detach_rx: watch::Receiver<u64>,
}

impl FrameWriter {
    /// Write one frame whose payload is `prefix` followed by `data`.
    async fn frame(&mut self, tag: u8, prefix: &[u8], data: &[u8]) -> Result<(), Stop> {
        let len = u32::try_from(prefix.len() + data.len()).map_err(|_| Stop::Failed)?;
        let mut header = Vec::with_capacity(5 + prefix.len());
        header.push(tag);
        header.extend_from_slice(&len.to_be_bytes());
        header.extend_from_slice(prefix);
        let Self { wr, detach_rx } = self;
        let finished = {
            let write = async {
                wr.write_all(&header).await?;
                if !data.is_empty() {
                    wr.write_all(data).await?;
                }
                wr.flush().await
            };
            tokio::pin!(write);
            tokio::select! {
                biased;
                result = &mut write => return result.map_err(|_| Stop::Failed),
                _ = detach_requested(detach_rx) => {}
            }
            // Finish the frame in progress, so the client can still read the
            // DETACHED frame after it if it is merely slow.
            matches!(
                tokio::time::timeout(DETACH_WRITE_GRACE, &mut write).await,
                Ok(Ok(()))
            )
        };
        if finished {
            let _ =
                tokio::time::timeout(DETACH_WRITE_GRACE, attach::write_frame(wr, S_DETACHED, &[]))
                    .await;
        }
        Err(Stop::Detached)
    }

    /// Tell the client it was detached, without waiting long for a client
    /// that does not read.
    async fn detached(&mut self) {
        let _ = tokio::time::timeout(
            DETACH_WRITE_GRACE,
            attach::write_frame(&mut self.wr, S_DETACHED, &[]),
        )
        .await;
    }

    async fn exit(&mut self, info: Option<ExitInfo>) {
        let _ = self.frame(S_EXIT, &[], &attach::exit_payload(info)).await;
    }

    async fn error(&mut self, message: &str) {
        let _ = self.frame(S_ERROR, &[], message.as_bytes()).await;
    }
}

/// Resolves when `babysit detach` asks attached clients to leave. Never
/// resolves once the sender is gone (the worker is shutting down).
async fn detach_requested(detach_rx: &mut watch::Receiver<u64>) {
    if detach_rx.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

fn lagged_message() -> String {
    format!(
        "attach output overflowed: the client fell more than {} MiB behind the session",
        crate::pane::CLIENT_QUEUE_CAP >> 20
    )
}

/// Serve an attached client: stream PTY output (plus the catch-up backlog)
/// out as frames, and apply the input/resize frames it sends back. Ends when
/// the client disconnects, the session exits, or a forced detach fires.
async fn handle_attach(
    rd: BufReader<tokio::net::unix::OwnedReadHalf>,
    wr: tokio::net::unix::OwnedWriteHalf,
    handle: Handle,
    cols: u16,
    rows: u16,
    since: Option<u64>,
    protocol: u8,
) -> Result<()> {
    // Watch for `babysit detach` before anything else: a detach that arrives
    // while this client is still being set up (or replaying a long range)
    // must remove it too.
    let mut out = FrameWriter {
        wr,
        detach_rx: handle.detach_tx.subscribe(),
    };
    // Track this client so worker shutdown can wait for it to drain.
    handle.attached.fetch_add(1, Ordering::SeqCst);
    let _attached_guard = AttachedGuard(handle.attached.clone());

    // Apply the client's terminal size to the PTY up front.
    if cols > 0 && rows > 0 {
        resize_pane(&handle, cols, rows).await;
    }

    // Mark the current value seen, so `changed()` reports only an exit that
    // happens after this point.
    let mut exit_rx = handle.exit_rx.clone();
    let exited = exit_rx.borrow_and_update().is_some();

    // Every client starts where it asked: at `since` (the log range up to
    // now, then live output), or with the backlog. An offset past the end is
    // an error, whatever the session's view.
    let subscription = match handle.hub.subscribe_resumable(since) {
        Ok(subscription) => subscription,
        Err(error) => {
            if protocol >= 1 {
                let _ = out.frame(S_READY, &[], &[]).await;
            }
            out.error(&error.to_string()).await;
            return Ok(());
        }
    };
    let log_path = handle.bs.output_log_path(&handle.session_id);

    // When a view command is configured, pipe this client's byte stream
    // (backlog or log range, then live) through it before rendering; the
    // recorded log and vt100 screenshot stay raw. The formatter is killed
    // when the `ViewChild` drops at the end of this fn, so it never outlives
    // the client.
    let mut notice = None;
    let mut view = None;
    let mut raw_subscription = None;
    match handle
        .view_cmd
        .as_deref()
        .filter(|cmd| !cmd.trim().is_empty())
    {
        Some(cmd) => {
            match spawn_view_filter(cmd, subscription, since, log_path, handle.exit_rx.clone()) {
                Ok(child) => view = Some(child),
                Err((error, subscription)) => {
                    notice = Some(format!(
                        "\r\nbabysit: the view command failed to start ({error:#}); showing raw output\r\n"
                    ));
                    raw_subscription = Some(subscription);
                }
            }
        }
        None => raw_subscription = Some(subscription),
    }

    // Raw protocol-v1 clients receive exact offsets: they can reconnect, and
    // a client that falls behind catches up from the log, without a gap or a
    // duplicate. View filters transform bytes, so they (and protocol-0
    // clients, and a raw stream after a notice) use plain output frames.
    let offsets = protocol >= 1 && view.is_none() && notice.is_none();
    let raw = raw_subscription.map(|subscription| RawStream::new(subscription, since, offsets));
    if protocol >= 1 && out.frame(S_READY, &[], &[]).await.is_err() {
        return Ok(());
    }

    // Reader half: client → PTY (input/resize). Runs as its own task so a
    // read mid-frame is never cancelled by the writer's select.
    let gone = Arc::new(Notify::new());
    let reader = {
        let gone = gone.clone();
        let handle = handle.clone();
        tokio::spawn(async move {
            let mut rd = rd;
            loop {
                // Bounded, so one bad header cannot make the worker
                // allocate up to 4 GiB.
                match attach::read_frame_max(&mut rd, MAX_CLIENT_FRAME).await {
                    Ok(Some((C_INPUT, payload))) => {
                        let pane = handle.cmd_pane.lock().await.clone();
                        pane.queue_input(payload).await;
                    }
                    Ok(Some((C_END_INPUT, _))) => {
                        let pane = handle.cmd_pane.lock().await.clone();
                        pane.end_input().await;
                    }
                    Ok(Some((C_RESIZE, payload))) if payload.len() == 4 => {
                        let cols = u16::from_be_bytes([payload[0], payload[1]]);
                        let rows = u16::from_be_bytes([payload[2], payload[3]]);
                        resize_pane(&handle, cols, rows).await;
                    }
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
            gone.notify_one();
        })
    };

    if let Some(notice) = notice
        && out.frame(S_OUTPUT, &[], notice.as_bytes()).await.is_err()
    {
        reader.abort();
        return Ok(());
    }
    match (view, raw) {
        (Some(view), _) => stream_view(&mut out, view, exit_rx, exited, &gone).await,
        (None, Some(raw)) => {
            stream_raw(&mut out, &handle, raw, exit_rx, exited, &gone).await;
        }
        (None, None) => {}
    }

    reader.abort();
    Ok(())
}

/// The output source of a raw (not view-filtered) attach.
struct RawStream {
    output: OutputReceiver,
    /// Chunks to send before the queue (after any replay): the fresh
    /// client's backlog, or for a resume (also after lagging) the output not
    /// yet in the log when it subscribed.
    pending: std::collections::VecDeque<OutputChunk>,
    /// Offset frames (protocol v1) rather than plain output frames. Only
    /// such a client catches up from the log after falling behind.
    offsets: bool,
    /// The offset of the next byte this client gets.
    next: u64,
    /// While catching up from the log: the end of the range to replay.
    replay_end: Option<u64>,
}

impl RawStream {
    fn new(
        subscription: crate::pane::ResumeSubscription,
        since: Option<u64>,
        offsets: bool,
    ) -> Self {
        let next = since
            .or(subscription.backlog.front().map(|chunk| chunk.offset))
            .unwrap_or(subscription.snapshot_end);
        Self {
            output: subscription.output,
            pending: subscription.backlog,
            offsets,
            next,
            // Only a resume reads the log; a fresh client starts with the
            // backlog.
            replay_end: replay_range_end(since, subscription.snapshot_end),
        }
    }
}

/// The end of the log range a client that asked for `since` replays before
/// live output, if it has one to replay.
fn replay_range_end(since: Option<u64>, snapshot_end: u64) -> Option<u64> {
    since
        .is_some_and(|since| since < snapshot_end)
        .then_some(snapshot_end)
}

/// Stream raw output: the backlog or the replayed log range, then live
/// chunks, then EXIT once the session has ended and everything queued before
/// the exit was sent. A protocol-v1 client that falls behind switches to
/// replaying the log from its next offset and then rejoins the live stream;
/// any other client is disconnected with an error frame.
async fn stream_raw(
    out: &mut FrameWriter,
    handle: &Handle,
    mut raw: RawStream,
    mut exit_rx: watch::Receiver<Option<ExitInfo>>,
    mut exited: bool,
    gone: &Notify,
) {
    let log_path = handle.bs.output_log_path(&handle.session_id);
    let mut log: Option<tokio::fs::File> = None;
    let mut buffer = Vec::new();
    loop {
        if let Some(end) = raw.replay_end {
            if raw.next < end {
                let read = read_log_block(&mut log, &log_path, raw.next, end, &mut buffer).await;
                let read = match read {
                    Ok(read) => read,
                    Err(error) => {
                        out.error(&format!("{error:#}")).await;
                        return;
                    }
                };
                let written = if raw.offsets {
                    out.frame(S_OUTPUT_OFFSET, &raw.next.to_be_bytes(), &buffer[..read])
                        .await
                } else {
                    out.frame(S_OUTPUT, &[], &buffer[..read]).await
                };
                if written.is_err() {
                    return;
                }
                raw.next += read as u64;
                continue;
            }
            raw.replay_end = None;
            log = None;
        }

        let item = if let Some(chunk) = raw.pending.pop_front() {
            Received::Chunk(chunk)
        } else if exited {
            // Everything the session wrote was queued before its exit was
            // announced: drain the queue, then report the exit.
            match raw.output.try_recv() {
                Some(item) => item,
                None => {
                    let info = *exit_rx.borrow();
                    out.exit(info).await;
                    return;
                }
            }
        } else {
            tokio::select! {
                biased;
                // Drain queued output before honoring exit, so the client
                // never loses the tail.
                item = raw.output.recv() => item,
                _ = exit_rx.changed() => {
                    exited = true;
                    continue;
                }
                _ = detach_requested(&mut out.detach_rx) => {
                    out.detached().await;
                    return;
                }
                _ = gone.notified() => return,
            }
        };

        match item {
            Received::Chunk(chunk) => {
                let written = if raw.offsets {
                    out.frame(S_OUTPUT_OFFSET, &chunk.offset.to_be_bytes(), &chunk.data)
                        .await
                } else {
                    out.frame(S_OUTPUT, &[], &chunk.data).await
                };
                if written.is_err() {
                    return;
                }
                raw.next = chunk.end();
            }
            Received::Lagged if raw.offsets => {
                // Catch up from the log: subscribe again (registering for
                // live output atomically with the current end), replay the
                // missed range, then continue with the new queue.
                match handle.hub.subscribe_resumable(Some(raw.next)) {
                    Ok(subscription) => {
                        raw.output = subscription.output;
                        raw.replay_end = Some(subscription.snapshot_end);
                        // Output not yet in the log when it subscribed.
                        raw.pending = subscription.backlog;
                    }
                    Err(error) => {
                        out.error(&format!("{error:#}")).await;
                        return;
                    }
                }
            }
            Received::Lagged => {
                out.error(&lagged_message()).await;
                return;
            }
        }
    }
}

/// Read the next block of the range `[offset, end)` of the output log into
/// `buffer` (bounded, so a long replay is sent as many small frames).
async fn read_log_block(
    file: &mut Option<tokio::fs::File>,
    path: &Path,
    offset: u64,
    end: u64,
    buffer: &mut Vec<u8>,
) -> Result<usize> {
    use std::io::SeekFrom;
    const BLOCK: usize = 64 * 1024;
    if file.is_none() {
        let mut opened = tokio::fs::File::open(path)
            .await
            .with_context(|| format!("opening {}", path.display()))?;
        opened.seek(SeekFrom::Start(offset)).await?;
        *file = Some(opened);
    }
    let file = file.as_mut().expect("opened above");
    buffer.resize(BLOCK, 0);
    let wanted = usize::try_from((end - offset).min(BLOCK as u64)).unwrap_or(BLOCK);
    let read = file.read(&mut buffer[..wanted]).await?;
    if read == 0 {
        return Err(std::io::Error::new(
            ErrorKind::UnexpectedEof,
            format!("output log ended before offset {end}"),
        )
        .into());
    }
    Ok(read)
}

/// Stream a `--view-cmd` formatter's output. When the session ends, the
/// formatter gets the rest of the output and EOF, and has
/// [`VIEW_DRAIN_GRACE`] to finish before the client gets EXIT. A formatter
/// that exits while the session runs detaches the client cleanly.
async fn stream_view(
    out: &mut FrameWriter,
    mut view: ViewChild,
    mut exit_rx: watch::Receiver<Option<ExitInfo>>,
    exited: bool,
    gone: &Notify,
) {
    let mut drain_deadline = exited.then(|| tokio::time::Instant::now() + VIEW_DRAIN_GRACE);
    loop {
        tokio::select! {
            biased;
            failure = view_failure(&mut view.failure) => {
                out.error(&failure).await;
                return;
            }
            bytes = view.output.recv() => match bytes {
                Some(bytes) => {
                    if out.frame(S_OUTPUT, &[], &bytes).await.is_err() {
                        return;
                    }
                }
                None => {
                    // The formatter finished: after the session's end that is
                    // the end of the formatted output.
                    let info = *exit_rx.borrow();
                    if info.is_some() {
                        out.exit(info).await;
                    } else {
                        // The session is still running but the formatter
                        // exited or crashed early. This is not worker death,
                        // so detach cleanly: the client restores the
                        // terminal and the session keeps running.
                        out.detached().await;
                    }
                    return;
                }
            },
            _ = exit_rx.changed(), if drain_deadline.is_none() => {
                drain_deadline = Some(tokio::time::Instant::now() + VIEW_DRAIN_GRACE);
            }
            _ = async {
                match drain_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => {
                // The formatter did not finish in time (it may ignore EOF):
                // report the exit without the rest of the formatted output.
                // The raw log is complete regardless.
                let info = *exit_rx.borrow();
                out.exit(info).await;
                return;
            }
            _ = detach_requested(&mut out.detach_rx) => {
                out.detached().await;
                return;
            }
            _ = gone.notified() => return,
        }
    }
}

/// Owns the per-client view-cmd formatter and its two pump tasks. On drop
/// (client detached/exited) it kills the formatter and aborts the pumps, so a
/// formatter process/task never outlives the client it was serving.
struct ViewChild {
    /// Formatted output for the client. Closes when the formatter exits.
    output: mpsc::Receiver<Vec<u8>>,
    /// Set when the formatter's input failed: it fell too far behind the
    /// session, or the log range it was asked to start from could not be
    /// read.
    failure: watch::Receiver<Option<String>>,
    child: Option<tokio::process::Child>,
    pumps: [tokio::task::JoinHandle<()>; 2],
}

impl Drop for ViewChild {
    fn drop(&mut self) {
        for p in &self.pumps {
            p.abort();
        }
        if let Some(mut child) = self.child.take() {
            // Reap the formatter so it never lingers as a zombie. Prefer a
            // background task that both kills and awaits the child: `kill()`
            // issues the signal and then `wait()`s, so a transient
            // `start_kill` failure is retried and the child is always reaped
            // when a runtime is available. Fall back to `start_kill` +
            // `kill_on_drop` (set at spawn) reaping via tokio's orphan queue
            // only when no runtime handle exists (e.g. dropped outside an
            // async context).
            match tokio::runtime::Handle::try_current() {
                Ok(rt) => {
                    rt.spawn(async move {
                        let _ = child.kill().await;
                    });
                }
                Err(_) => {
                    let _ = child.start_kill();
                    drop(child);
                }
            }
        }
    }
}

/// Spawn `sh -c <view_cmd>` and splice it between the hub and an attached
/// client: the client's output (the log range from `since` up to the
/// subscription, or the backlog, then live output) is written to the
/// formatter's stdin, and its stdout is forwarded to the client.
///
/// A spawn failure hands the subscription back with the error, so the
/// caller can still stream raw output.
///
/// Once the session has ended (`exit_rx`), the feed writes what is still
/// queued and closes stdin, so the formatter sees EOF, flushes any buffered
/// output and exits, which closes the client's output channel.
fn spawn_view_filter(
    view_cmd: &str,
    subscription: crate::pane::ResumeSubscription,
    since: Option<u64>,
    log_path: std::path::PathBuf,
    mut exit_rx: watch::Receiver<Option<ExitInfo>>,
) -> std::result::Result<ViewChild, (anyhow::Error, crate::pane::ResumeSubscription)> {
    // The formatter is a child of the worker: it must not inherit the
    // worker's private environment or stray descriptors.
    let spawned = tokio::process::Command::from(crate::run::child_command("sh"))
        .arg("-c")
        .arg(view_cmd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("spawning view-cmd")
        .and_then(|mut child| {
            let stdin = child.stdin.take().context("view-cmd stdin")?;
            let stdout = child.stdout.take().context("view-cmd stdout")?;
            Ok((child, stdin, stdout))
        });
    let (child, mut stdin, mut stdout) = match spawned {
        Ok(spawned) => spawned,
        Err(error) => return Err((error, subscription)),
    };
    let crate::pane::ResumeSubscription {
        mut output,
        snapshot_end,
        backlog,
    } = subscription;
    let replay = since.zip(replay_range_end(since, snapshot_end));
    let (tx, rx) = mpsc::channel::<Vec<u8>>(VIEW_OUTPUT_QUEUE);
    let (failure_tx, failure) = watch::channel(None);

    // hub → formatter stdin. `write_all` already pushes each chunk into the
    // pipe, so no per-chunk `flush` is needed; dropping `stdin` at the end of
    // this task closes the pipe and delivers EOF to the formatter. A write
    // error (the formatter exited) ends the feed: the worker ignores SIGPIPE.
    let feed = {
        tokio::spawn(async move {
            // A resume first replays the log range up to the subscription.
            if let Some((mut next, end)) = replay {
                let mut file = None;
                let mut buffer = Vec::new();
                while next < end {
                    match read_log_block(&mut file, &log_path, next, end, &mut buffer).await {
                        Ok(read) => {
                            if !feed_view(&mut stdin, &buffer[..read], &output, &failure_tx).await {
                                return;
                            }
                            next += read as u64;
                        }
                        Err(error) => {
                            failure_tx.send_replace(Some(format!("{error:#}")));
                            return;
                        }
                    }
                }
            }
            let mut pending = backlog;
            let mut exited = exit_rx.borrow_and_update().is_some();
            loop {
                let item = if let Some(chunk) = pending.pop_front() {
                    Received::Chunk(chunk)
                } else if exited {
                    match output.try_recv() {
                        Some(item) => item,
                        None => break,
                    }
                } else {
                    tokio::select! {
                        biased;
                        item = output.recv() => item,
                        _ = exit_rx.changed() => {
                            exited = true;
                            continue;
                        }
                    }
                };
                match item {
                    Received::Chunk(chunk) => {
                        if !feed_view(&mut stdin, &chunk.data, &output, &failure_tx).await {
                            break;
                        }
                    }
                    Received::Lagged => {
                        failure_tx.send_replace(Some(lagged_message()));
                        break;
                    }
                }
            }
            // stdin dropped here → EOF to the formatter.
        })
    };

    // formatter stdout → client. Ends when the formatter exits (EOF) or the
    // client's receiver is dropped. The bounded channel makes a slow client
    // slow down the formatter.
    let drain = tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    Ok(ViewChild {
        output: rx,
        failure,
        child: Some(child),
        pumps: [feed, drain],
    })
}

/// Write `data` to a formatter's stdin. False once the feed must end: the
/// formatter is gone, or it stopped reading and its client fell too far
/// behind the session (which is recorded as the failure).
async fn feed_view(
    stdin: &mut tokio::process::ChildStdin,
    data: &[u8],
    output: &OutputReceiver,
    failure: &watch::Sender<Option<String>>,
) -> bool {
    tokio::select! {
        written = stdin.write_all(data) => written.is_ok(),
        _ = output.lagged() => {
            failure.send_replace(Some(lagged_message()));
            false
        }
    }
}

/// Resolves with a view client's input failure once there is one; never if
/// its feed ends without one.
async fn view_failure(failure: &mut watch::Receiver<Option<String>>) -> String {
    // The borrow ends here: it must not be held across an await.
    let message = (failure.wait_for(Option::is_some).await)
        .ok()
        .map(|message| message.clone().unwrap_or_default());
    match message {
        Some(message) => message,
        None => std::future::pending().await,
    }
}

/// Resize the session's terminal and record the size, so a screenshot rendered
/// from the log after the worker is gone uses it. Recording is best-effort.
async fn resize_pane(handle: &Handle, cols: u16, rows: u16) {
    handle.cmd_pane.lock().await.clone().resize(rows, cols);
    if cols > 0 && rows > 0 {
        let _ = session::write_size(&handle.bs, &handle.session_id, (cols, rows)).await;
    }
}

/// The `log` request, kept for older clients (current ones read the file
/// themselves). `tail` reads only the end of the log.
async fn read_log(path: &Path, tail: Option<usize>, raw: bool) -> Result<serde_json::Value> {
    let (text, _) = crate::logfile::read_log_text(path.to_path_buf(), tail, raw, None).await?;
    Ok(serde_json::json!({"text": text}))
}

/// Return the last `n` lines of `text`, preserving the original bytes.
///
/// A single trailing newline terminates the final line rather than starting
/// an empty one, so `last_n_lines("a\nb\nc\n", 2)` is `"b\nc\n"` (two lines),
/// not `"c\n"`.
pub fn last_n_lines(text: &str, n: usize) -> String {
    if n == 0 {
        return String::new();
    }
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    let mut start = 0;
    for (seen, (i, _)) in trimmed.rmatch_indices('\n').enumerate() {
        if seen + 1 == n {
            start = i + 1;
            break;
        }
    }
    text[start..].to_string()
}

/// Decrements the attached-client counter when an attach handler ends, on
/// any exit path.
struct AttachedGuard(Arc<AtomicUsize>);

impl Drop for AttachedGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Best-effort cleanup: remove the socket file, and its per-root directory
/// once no other session of that root still has a socket there (`remove_dir`
/// only removes an empty directory). Without this, every state root ever used
/// leaves an empty directory behind in `~/.babysit-sockets`. Called on
/// graceful shutdown.
pub fn cleanup(bs: &Babysit, session_id: &str) {
    let paths = std::iter::once(bs.control_socket_path(session_id))
        .chain(bs.spill_control_socket_path(session_id));
    for path in paths {
        let _ = std::fs::remove_file(&path);
        if let Some(parent) = path.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
    let _ = std::fs::remove_file(bs.legacy_control_socket_path(session_id));
}

#[cfg(test)]
mod tests {
    use super::{
        Handle, Request, cleanup, dispatch, ensure_private_dir, handle_attach, handle_conn,
        last_n_lines, secure_socket, send_keyed,
    };
    use crate::pane::{CLIENT_QUEUE_CAP, ExitInfo, OutputHub, Pane};
    use crate::{attach, paths::Babysit};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, BufReader};
    use tokio::net::UnixListener;
    use tokio::net::UnixStream;
    use tokio::sync::mpsc;
    use tokio::sync::watch;

    #[tokio::test]
    async fn hashed_socket_for_long_root_binds_in_private_directory() {
        let bs = Babysit::new(format!("/tmp/{}", "long-root-".repeat(20)));
        let path = bs.control_socket_path(&"x".repeat(64));
        let root_dir = path.parent().unwrap();
        let user_dir = root_dir.parent().unwrap();
        ensure_private_dir(user_dir).unwrap();
        ensure_private_dir(root_dir).unwrap();
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        secure_socket(&path).unwrap();
        assert!(path.as_os_str().as_encoded_bytes().len() < 100);
        assert_eq!(
            std::fs::metadata(root_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        drop(listener);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn private_dir_is_created_under_a_missing_root() {
        let base = std::env::temp_dir().join(format!("babysit-fresh-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join(".babysit");
        let dir = root.join("tailnet");
        ensure_private_dir(&dir).unwrap();
        for created in [&base, &root, &dir] {
            let metadata = std::fs::symlink_metadata(created).unwrap();
            assert!(metadata.is_dir(), "{} is a directory", created.display());
            assert_eq!(
                metadata.permissions().mode() & 0o077,
                0,
                "{} is private",
                created.display()
            );
        }
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        // Idempotent on an existing directory.
        ensure_private_dir(&dir).unwrap();
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn private_dir_rejects_symlinks_and_files() {
        let base = std::env::temp_dir().join(format!("babysit-private-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("real")).unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
        std::fs::write(base.join("file"), "").unwrap();
        let link = ensure_private_dir(&base.join("link")).unwrap_err();
        assert!(
            link.to_string().contains("not a real directory"),
            "{link:#}"
        );
        let file = ensure_private_dir(&base.join("file")).unwrap_err();
        assert!(file.to_string().contains("private directory"), "{file:#}");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn cleanup_removes_the_root_socket_directory_after_its_last_socket() {
        let bs = Babysit::new(format!("/tmp/babysit-cleanup-{}", std::process::id()));
        let first = bs.control_socket_path("first");
        let second = bs.control_socket_path("second");
        let root_dir = first.parent().unwrap().to_path_buf();
        ensure_private_dir(root_dir.parent().unwrap()).unwrap();
        ensure_private_dir(&root_dir).unwrap();
        std::fs::write(&first, "").unwrap();
        std::fs::write(&second, "").unwrap();

        cleanup(&bs, "first");
        assert!(!first.exists());
        assert!(root_dir.exists(), "a sibling socket keeps the directory");
        cleanup(&bs, "second");
        assert!(
            !root_dir.exists(),
            "the last cleanup removes the empty directory"
        );
    }

    /// A worker-side session for attach tests: a real hub and log, a `cat`
    /// pane, and the channels the main loop would own.
    struct TestSession {
        root: std::path::PathBuf,
        handle: Handle,
        hub: Arc<OutputHub>,
        exit_tx: watch::Sender<Option<ExitInfo>>,
        detach_tx: Arc<watch::Sender<u64>>,
    }

    impl TestSession {
        fn new(label: &str, view_cmd: Option<&str>) -> Self {
            Self::with_command(label, view_cmd, &["cat"])
        }

        fn with_command(label: &str, view_cmd: Option<&str>, cmd: &[&str]) -> Self {
            let cmd: Vec<String> = cmd.iter().map(|arg| (*arg).to_owned()).collect();
            let root = std::env::temp_dir().join(format!(
                "babysit-{label}-{}-{}",
                std::process::id(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
            ));
            let bs = Babysit::new(&root);
            std::fs::create_dir_all(bs.session_dir("s")).unwrap();
            let hub = OutputHub::new();
            hub.configure_log(&bs.output_log_path("s")).unwrap();
            let pane =
                Arc::new(Pane::spawn(&cmd, 24, 80, &[], None, OutputHub::new(), false).unwrap());
            let (action_tx, _) = mpsc::unbounded_channel();
            let (exit_tx, exit_rx) = watch::channel(None);
            let detach_tx = Arc::new(watch::channel(0).0);
            let handle = Handle::new(
                bs,
                "s".into(),
                pane,
                action_tx,
                hub.clone(),
                exit_rx,
                detach_tx.clone(),
                Arc::new(AtomicUsize::new(0)),
                view_cmd.map(String::from),
            );
            Self {
                root,
                handle,
                hub,
                exit_tx,
                detach_tx,
            }
        }

        /// Start serving an attach; returns the client end and the handler.
        fn attach(
            &self,
            since: Option<u64>,
            protocol: u8,
        ) -> (UnixStream, tokio::task::JoinHandle<anyhow::Result<()>>) {
            let (client, server) = UnixStream::pair().unwrap();
            let (rd, wr) = server.into_split();
            let task = tokio::spawn(handle_attach(
                BufReader::new(rd),
                wr,
                self.handle.clone(),
                0,
                0,
                since,
                protocol,
            ));
            (client, task)
        }

        fn detach(&self) {
            self.detach_tx.send_modify(|generation| *generation += 1);
        }

        fn exit(&self, code: i32) {
            self.exit_tx.send_replace(Some(ExitInfo {
                code: Some(code),
                signaled: false,
            }));
        }
    }

    impl Drop for TestSession {
        fn drop(&mut self) {
            if let Ok(pane) = self.handle.cmd_pane.try_lock() {
                let _ = pane.force_kill();
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// A repeated key writes nothing and gets the first outcome back, marked
    /// as a duplicate; invalid keys are refused.
    #[tokio::test]
    async fn a_repeated_send_key_returns_the_first_outcome() {
        let session = TestSession::new("send-key", None);
        let first = send_keyed(&session.handle, "hi".into(), true, "k").await;
        assert!(first.ok, "{:?}", first.error);
        assert_eq!(first.data["sent"], 3);
        assert_eq!(first.data["duplicate"], false);
        let offset = first.data["offset"].clone();
        let again = send_keyed(&session.handle, "other text".into(), false, "k").await;
        assert!(again.ok, "{:?}", again.error);
        assert_eq!(again.data["sent"], 3);
        assert_eq!(again.data["offset"], offset);
        assert_eq!(again.data["duplicate"], true);
        // A different key sends.
        let other = send_keyed(&session.handle, "x".into(), false, "k2").await;
        assert_eq!(other.data["duplicate"], false);
        for key in [String::new(), "k".repeat(257)] {
            let refused = send_keyed(&session.handle, "x".into(), true, &key).await;
            assert!(!refused.ok);
            assert!(refused.data.is_null(), "{:?}", refused.data);
        }
    }

    /// A send that wrote nothing (the command closed its stdin) is not
    /// recorded: a retry with the key sends again.
    #[tokio::test]
    async fn a_send_key_that_wrote_nothing_can_be_retried() {
        let session = TestSession::with_command(
            "send-key-closed",
            None,
            &["sh", "-c", "exec 0<&-; exec sleep 30"],
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut attempt = 0;
        let key = loop {
            // The shell may not have closed stdin yet; each success records
            // its key, so every attempt uses a new one.
            let key = format!("k{attempt}");
            if !send_keyed(&session.handle, "hi".into(), true, &key)
                .await
                .ok
            {
                break key;
            }
            assert!(std::time::Instant::now() < deadline, "input never failed");
            attempt += 1;
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let retry = send_keyed(&session.handle, "hi".into(), true, &key).await;
        assert!(!retry.ok);
        assert!(
            retry
                .error
                .as_deref()
                .unwrap()
                .to_lowercase()
                .contains("broken pipe"),
            "{:?}",
            retry.error
        );
        assert!(retry.data.is_null(), "recorded: {:?}", retry.data);
    }

    /// A send that timed out after its input was handed over is recorded as
    /// failed; a request with the key that arrives meanwhile waits for it and
    /// gets the same failure, as does a later one.
    #[tokio::test]
    async fn a_send_key_in_flight_and_a_recorded_failure_are_shared() {
        let session = TestSession::with_command("send-key-stalled", None, &["sleep", "30"]);
        // More than a pipe buffer holds.
        let text = "x".repeat(100 * 1024);
        let started = std::time::Instant::now();
        let (first, second) = tokio::join!(
            send_keyed(&session.handle, text.clone(), true, "k"),
            async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                send_keyed(&session.handle, text.clone(), true, "k").await
            }
        );
        assert!(started.elapsed() < Duration::from_secs(8));
        assert!(!first.ok && !second.ok);
        assert!(first.error.as_deref().unwrap().contains("timed out"));
        assert_eq!(first.error, second.error);
        assert_eq!(first.data["duplicate"], false);
        assert_eq!(second.data["duplicate"], true);
        let later = send_keyed(&session.handle, "y".into(), true, "k").await;
        assert_eq!(later.error, first.error);
        assert_eq!(later.data["duplicate"], true);
    }

    /// A send without a key is answered as before: no `duplicate` field.
    #[tokio::test]
    async fn a_send_without_a_key_is_unchanged() {
        let session = TestSession::new("send-plain", None);
        let data = dispatch(
            Request::Send {
                text: "hi".into(),
                newline: true,
            },
            &session.handle,
            None,
        )
        .await
        .unwrap();
        assert_eq!(data, serde_json::json!({ "sent": 3, "offset": 0 }));
    }

    /// While the log writer is behind, `send` and `read_output`
    /// answer with the output itself, not the log: offsets are output
    /// offsets, and the output past the log comes from memory.
    #[tokio::test]
    async fn offsets_and_output_come_from_memory_while_the_log_is_behind() {
        let session = TestSession::new("read-output", Some("cat >/dev/null"));
        let log = session.handle.bs.output_log_path("s");
        session.hub.set_retry_for_test(Duration::from_secs(600));
        session.hub.broadcast(b"disk ");
        session.hub.settle_for_test();
        session.hub.break_log_for_test(&log);
        session.hub.broadcast(b"memory");
        session.hub.settle_for_test();
        assert_eq!(std::fs::metadata(&log).unwrap().len(), 5);

        // What `status` reports as `output_bytes`.
        assert_eq!(session.hub.output_end(), 11);
        let read = |since, max| dispatch(Request::ReadOutput { since, max }, &session.handle, None);
        let data = read(5, 100).await.unwrap();
        assert_eq!(data["end"], 11);
        assert_eq!(
            super::unhex(data["hex"].as_str().unwrap()).unwrap(),
            b"memory"
        );
        let data = read(7, 2).await.unwrap();
        assert_eq!(super::unhex(data["hex"].as_str().unwrap()).unwrap(), b"mo");
        assert_eq!(read(0, 100).await.unwrap()["on_disk"], true);
        assert_eq!(read(u64::MAX, 0).await.unwrap()["hex"], "");
        let sent = dispatch(
            Request::Send {
                text: "x".into(),
                newline: false,
            },
            &session.handle,
            None,
        )
        .await
        .unwrap();
        assert_eq!(sent["offset"], 11);
    }

    #[test]
    fn hex_round_trips() {
        let bytes: Vec<u8> = (0..=255).collect();
        assert_eq!(super::unhex(&super::hex(&bytes)).unwrap(), bytes);
        assert_eq!(super::unhex("abc"), None);
        assert_eq!(super::unhex("zz"), None);
    }

    /// A failing log write flags the session with a note, and the note is
    /// cleared once the writer, retrying on its own, wrote the missing output
    /// and the log is exact.
    #[tokio::test]
    async fn capture_note_is_cleared_after_recovery() {
        let session = TestSession::new("capture-note", None);
        let bs = session.handle.bs.clone();
        let log = bs.output_log_path("s");
        let watcher = super::spawn_capture_watcher(session.handle.clone());
        let note = || crate::session::read_note(&bs, "s");
        async fn until(mut check: impl AsyncFnMut() -> bool) {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !check().await {
                assert!(std::time::Instant::now() < deadline, "timed out");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        session.hub.set_retry_for_test(Duration::from_millis(20));
        session.hub.broadcast(b"one ");
        session.hub.settle_for_test();
        session.hub.break_log_for_test(&log);
        session.hub.broadcast(b"two ");
        until(async || note().await.is_some_and(|n| n.contains("failed at byte 4"))).await;

        // No more output: the writer retries by itself.
        session.hub.repair_log_for_test(&log);
        until(async || note().await.is_none()).await;
        assert_eq!(std::fs::read(&log).unwrap(), b"one two ");

        // A note that replaced the watcher's is left alone.
        session.hub.break_log_for_test(&log);
        session.hub.broadcast(b"!");
        until(async || note().await.is_some()).await;
        crate::session::write_note(&bs, "s", "user note")
            .await
            .unwrap();
        session.hub.repair_log_for_test(&log);
        session.hub.broadcast(b"?");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(note().await.as_deref(), Some("user note"));
        watcher.abort();
    }

    /// Output bytes that encode their own offset, so a gap or a duplicate
    /// shows up as a mismatch.
    fn pattern(offset: u64, len: usize) -> Vec<u8> {
        (offset..offset + len as u64)
            .map(|index| (index % 251) as u8)
            .collect()
    }

    async fn next_frame(client: &mut UnixStream) -> (u8, Vec<u8>) {
        tokio::time::timeout(Duration::from_secs(10), attach::read_frame(client))
            .await
            .expect("timed out waiting for a frame")
            .unwrap()
            .expect("the attach closed")
    }

    async fn finished(task: tokio::task::JoinHandle<anyhow::Result<()>>) {
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("the attach handler did not end")
            .unwrap()
            .unwrap();
    }

    /// Read offset frames until EXIT, checking that they are contiguous from
    /// `start` and carry the expected bytes. Returns the end offset and the
    /// exit code.
    async fn read_resumable_until_exit(client: &mut UnixStream, start: u64) -> (u64, i32) {
        let mut next = start;
        loop {
            match next_frame(client).await {
                (attach::S_OUTPUT_OFFSET, payload) => {
                    let offset = u64::from_be_bytes(payload[..8].try_into().unwrap());
                    assert_eq!(offset, next, "gap or duplicate in the offset stream");
                    let data = &payload[8..];
                    assert!(
                        data == pattern(offset, data.len()),
                        "wrong bytes at {offset}"
                    );
                    next += data.len() as u64;
                }
                (attach::S_EXIT, payload) => return (next, attach::parse_exit(&payload)),
                (tag, payload) => panic!(
                    "unexpected frame {tag}: {}",
                    String::from_utf8_lossy(&payload)
                ),
            }
        }
    }

    /// A protocol-v1 client that stops reading falls behind the bounded
    /// queue, then catches up from the log and rejoins the live stream: the
    /// offsets stay exact across the switch (no gap, no duplicate), and EXIT
    /// comes after all output.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lagging_resumable_client_catches_up_from_the_log_exactly() {
        let session = TestSession::new("attach-lag", None);
        session.hub.broadcast(&pattern(0, 1000));
        let (mut client, task) = session.attach(None, 1);
        assert_eq!(next_frame(&mut client).await.0, attach::S_READY);
        // Not reading: the handler blocks on the socket and the queue
        // overflows several times over.
        let mut offset = 1000;
        while offset < 1000 + 3 * CLIENT_QUEUE_CAP as u64 {
            session.hub.broadcast(&pattern(offset, 8192));
            offset += 8192;
        }
        // Keep producing while the client catches up.
        let hub = session.hub.clone();
        let producer = std::thread::spawn(move || {
            for round in 0..1024 {
                hub.broadcast(&pattern(offset, 4096));
                offset += 4096;
                if round % 64 == 0 {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            offset
        });
        let reader = tokio::spawn(async move {
            let result = read_resumable_until_exit(&mut client, 0).await;
            (client, result)
        });
        let end = tokio::task::spawn_blocking(move || producer.join().unwrap())
            .await
            .unwrap();
        session.exit(3);
        let (_client, (received_end, code)) = reader.await.unwrap();
        assert_eq!(received_end, end);
        assert_eq!(code, 3);
        finished(task).await;
    }

    /// A protocol-v1 client that lags while the log writer is blocked (a
    /// stalled disk) catches up from the log up to where the log ends, then
    /// gets the output not yet written from memory: nothing is skipped.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_client_that_lags_during_a_stuck_log_write_misses_nothing() {
        let session = TestSession::new("attach-lag-stuck", None);
        session.hub.broadcast(&pattern(0, 1000));
        let (mut client, task) = session.attach(None, 1);
        assert_eq!(next_frame(&mut client).await.0, attach::S_READY);
        // Not reading: the handler blocks on the socket and its queue lags.
        let mut offset = 1000;
        while offset < 1000 + 3 * CLIENT_QUEUE_CAP as u64 {
            session.hub.broadcast(&pattern(offset, 8192));
            offset += 8192;
        }
        session.hub.settle_for_test();
        // The log is now a pipe nobody reads: the writer blocks, so the log
        // ends at `on_disk` while the output after it is only in memory.
        let on_disk = offset;
        let stuck = 256 * 1024;
        let (mut pipe_reader, pipe_writer) = std::io::pipe().unwrap();
        session
            .hub
            .replace_log_for_test(Some(std::fs::File::from(std::os::fd::OwnedFd::from(
                pipe_writer,
            ))));
        session.hub.broadcast(&pattern(on_disk, stuck));
        let probe = session.hub.subscribe_resumable(Some(on_disk)).unwrap();
        assert_eq!(probe.snapshot_end, on_disk);
        let tail = probe.backlog_joined().unwrap();
        assert_eq!((tail.offset, tail.data.len()), (on_disk, stuck));
        drop(probe);
        let log_path = session.handle.bs.output_log_path("s");
        let log_len = || std::fs::metadata(&log_path).unwrap().len();
        assert_eq!(log_len(), on_disk);

        // The client reads again: it replays `[next, on_disk)` from the log,
        // then gets the stuck output from memory while the write still blocks.
        let end = on_disk + stuck as u64;
        let mut next = 0;
        while next < end {
            let (tag, payload) = next_frame(&mut client).await;
            assert_eq!(tag, attach::S_OUTPUT_OFFSET);
            let offset = u64::from_be_bytes(payload[..8].try_into().unwrap());
            assert_eq!(offset, next, "gap or duplicate in the offset stream");
            assert!(payload[8..] == pattern(offset, payload.len() - 8));
            next += (payload.len() - 8) as u64;
        }
        assert_eq!(log_len(), on_disk, "the log write did not block");

        // The disk catches up: what the pipe got goes to the log file.
        let hub = session.hub.clone();
        let copy_to = log_path.clone();
        tokio::task::spawn_blocking(move || {
            let mut log = std::fs::OpenOptions::new()
                .append(true)
                .open(&copy_to)
                .unwrap();
            let drained = std::thread::spawn(move || {
                std::io::copy(&mut pipe_reader, &mut log).unwrap();
            });
            hub.settle_for_test();
            // Closes the pipe, so the copy ends.
            hub.replace_log_for_test(Some(
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&copy_to)
                    .unwrap(),
            ));
            drained.join().unwrap();
        })
        .await
        .unwrap();
        session.hub.broadcast(&pattern(end, 100));
        session.exit(0);
        assert_eq!(
            read_resumable_until_exit(&mut client, end).await,
            (end + 100, 0)
        );
        finished(task).await;
    }

    /// A resume from an offset replays the log range in bounded frames, then
    /// continues live.
    #[tokio::test]
    async fn a_resumed_attach_replays_the_log_range_then_live_output() {
        let session = TestSession::new("attach-resume", None);
        session.hub.broadcast(&pattern(0, 200_000));
        session.hub.settle_for_test();
        let (mut client, task) = session.attach(Some(10), 1);
        assert_eq!(next_frame(&mut client).await.0, attach::S_READY);
        session.hub.broadcast(&pattern(200_000, 5));
        let mut frames = 0;
        let mut next = 10;
        while next < 200_005 {
            let (tag, payload) = next_frame(&mut client).await;
            assert_eq!(tag, attach::S_OUTPUT_OFFSET);
            let offset = u64::from_be_bytes(payload[..8].try_into().unwrap());
            assert_eq!(offset, next);
            assert!(payload[8..] == pattern(offset, payload.len() - 8));
            next += (payload.len() - 8) as u64;
            frames += 1;
        }
        assert!(frames >= 4, "large ranges should not be one frame");
        session.exit(0);
        assert_eq!(next_frame(&mut client).await.0, attach::S_EXIT);
        finished(task).await;
    }

    /// A protocol-0 client cannot resume, so falling behind disconnects it
    /// with an error frame.
    #[tokio::test]
    async fn a_lagging_legacy_client_is_disconnected_with_an_error() {
        let session = TestSession::new("attach-legacy-lag", None);
        let (mut client, task) = session.attach(None, 0);
        // Protocol 0 has no READY frame: let the handler subscribe.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut offset = 0;
        while offset < 2 * CLIENT_QUEUE_CAP as u64 {
            session.hub.broadcast(&pattern(offset, 8192));
            offset += 8192;
        }
        loop {
            match next_frame(&mut client).await {
                (attach::S_OUTPUT, _) => {}
                (attach::S_ERROR, message) => {
                    assert!(String::from_utf8_lossy(&message).contains("overflowed"));
                    break;
                }
                (tag, _) => panic!("unexpected frame {tag}"),
            }
        }
        finished(task).await;
    }

    /// `babysit detach` removes a client whose socket stopped draining, both
    /// in the live stream and while it replays a long range.
    #[tokio::test]
    async fn detach_removes_a_client_whose_writes_are_stalled() {
        let session = TestSession::new("attach-stalled", None);
        // A long range to replay.
        let mut offset = 0;
        while offset < 4 << 20 {
            session.hub.broadcast(&pattern(offset, 65536));
            offset += 65536;
        }
        let (_replaying, replay_task) = session.attach(Some(0), 1);
        let (_live, live_task) = session.attach(None, 1);
        session.hub.broadcast(&pattern(offset, 65536));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!replay_task.is_finished() && !live_task.is_finished());
        session.detach();
        finished(replay_task).await;
        finished(live_task).await;
    }

    async fn read_view_until_end(client: &mut UnixStream) -> (Vec<u8>, u8, Vec<u8>) {
        let mut text = Vec::new();
        loop {
            match next_frame(client).await {
                (attach::S_READY, _) => {}
                (attach::S_OUTPUT, bytes) => text.extend_from_slice(&bytes),
                (tag, payload) => return (text, tag, payload),
            }
        }
    }

    /// Attaching with a view command to a session that already exited shows
    /// the formatted backlog, then EXIT (it used to send EXIT at once).
    #[tokio::test]
    async fn a_view_attach_to_an_exited_session_gets_the_formatted_backlog() {
        let session = TestSession::new("view-exited", Some("tr a-z A-Z"));
        session.hub.broadcast(b"abc\n");
        session.exit(4);
        let (mut client, task) = session.attach(None, 1);
        let (text, tag, payload) = read_view_until_end(&mut client).await;
        assert_eq!(text, b"ABC\n");
        assert_eq!(tag, attach::S_EXIT);
        assert_eq!(attach::parse_exit(&payload), 4);
        finished(task).await;
    }

    /// When the session ends while a view client is attached, the formatter
    /// gets the rest of the output before EXIT.
    #[tokio::test]
    async fn a_view_attach_gets_the_formatted_tail_before_exit() {
        let session = TestSession::new("view-tail", Some("tr a-z A-Z"));
        let (mut client, task) = session.attach(None, 1);
        assert_eq!(next_frame(&mut client).await.0, attach::S_READY);
        session.hub.broadcast(b"abc\n");
        session.hub.broadcast(b"tail\n");
        session.exit(0);
        // `tr` writes to a pipe only at EOF, so this also shows that the
        // formatter's stdin is closed once the session ends.
        let (text, tag, _) = read_view_until_end(&mut client).await;
        assert_eq!(text, b"ABC\nTAIL\n");
        assert_eq!(tag, attach::S_EXIT);
        finished(task).await;
    }

    /// A formatter that exits while the session runs detaches the client
    /// cleanly (the worker ignores SIGPIPE from the feed).
    #[tokio::test]
    async fn a_view_formatter_that_exits_early_detaches_the_client() {
        let session = TestSession::new("view-early", Some("exit 0"));
        session.hub.broadcast(&vec![b'x'; 1 << 20]);
        let (mut client, task) = session.attach(None, 1);
        let feeder = {
            let hub = session.hub.clone();
            tokio::spawn(async move {
                for _ in 0..50 {
                    hub.broadcast(&[b'y'; 8192]);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
        };
        let (_, tag, _) = read_view_until_end(&mut client).await;
        assert_eq!(tag, attach::S_DETACHED);
        finished(task).await;
        feeder.await.unwrap();
    }

    /// A formatter that cannot keep up falls behind the bounded queue: the
    /// client is disconnected with an error instead of growing the worker.
    #[tokio::test]
    async fn a_view_formatter_that_falls_behind_ends_the_attach() {
        let session = TestSession::new("view-lag", Some("exec sleep 30"));
        let (mut client, task) = session.attach(None, 1);
        assert_eq!(next_frame(&mut client).await.0, attach::S_READY);
        let mut offset = 0;
        while offset < 2 * CLIENT_QUEUE_CAP as u64 {
            session.hub.broadcast(&pattern(offset, 8192));
            offset += 8192;
            tokio::task::yield_now().await;
        }
        let (_, tag, message) = read_view_until_end(&mut client).await;
        assert_eq!(tag, attach::S_ERROR);
        assert!(String::from_utf8_lossy(&message).contains("overflowed"));
        finished(task).await;
    }

    /// While log writes fail, a fresh attach works (it needs only the
    /// backlog), and so does a resume: the log part from disk, the unwritten
    /// part from memory.
    #[tokio::test]
    async fn attaches_work_while_log_writes_fail() {
        let session = TestSession::new("attach-log-error", None);
        session.hub.broadcast(b"abc");
        session.hub.settle_for_test();
        session
            .hub
            .break_log_for_test(&session.handle.bs.output_log_path("s"));
        session.hub.broadcast(b"def");
        let (mut fresh, fresh_task) = session.attach(None, 1);
        assert_eq!(next_frame(&mut fresh).await.0, attach::S_READY);
        let (tag, payload) = next_frame(&mut fresh).await;
        assert_eq!(tag, attach::S_OUTPUT_OFFSET);
        assert_eq!(&payload[..8], &0u64.to_be_bytes());
        assert_eq!(&payload[8..], b"abcdef");
        session.hub.settle_for_test();
        let (mut resumed, resumed_task) = session.attach(Some(1), 1);
        assert_eq!(next_frame(&mut resumed).await.0, attach::S_READY);
        let mut got = Vec::new();
        while got.len() < 5 {
            let (tag, payload) = next_frame(&mut resumed).await;
            assert_eq!(tag, attach::S_OUTPUT_OFFSET);
            let offset = u64::from_be_bytes(payload[..8].try_into().unwrap());
            assert_eq!(offset, 1 + got.len() as u64);
            got.extend_from_slice(&payload[8..]);
        }
        assert_eq!(got, b"bcdef");
        session.exit(0);
        assert_eq!(next_frame(&mut fresh).await.0, attach::S_EXIT);
        assert_eq!(next_frame(&mut resumed).await.0, attach::S_EXIT);
        finished(fresh_task).await;
        finished(resumed_task).await;
    }

    /// A view attach starts where the client asked, as a raw one does: from
    /// `since` (the log range, then live output, so `--from-now` skips the
    /// old output), and an offset past the end is an error.
    #[tokio::test]
    async fn a_view_attach_honors_since() {
        let session = TestSession::new("view-since", Some("cat"));
        session.hub.broadcast(b"OLD\n");
        let (mut from_now, now_task) = session.attach(Some(4), 1);
        let (mut resumed, resumed_task) = session.attach(Some(2), 1);
        assert_eq!(next_frame(&mut from_now).await.0, attach::S_READY);
        assert_eq!(next_frame(&mut resumed).await.0, attach::S_READY);
        let (mut beyond, beyond_task) = session.attach(Some(5), 1);
        let (text, tag, message) = read_view_until_end(&mut beyond).await;
        assert!(text.is_empty());
        assert_eq!(tag, attach::S_ERROR);
        assert!(String::from_utf8_lossy(&message).contains("beyond"));
        finished(beyond_task).await;

        session.hub.broadcast(b"NEW\n");
        session.exit(0);
        let (text, tag, _) = read_view_until_end(&mut from_now).await;
        assert_eq!(String::from_utf8_lossy(&text), "NEW\n");
        assert_eq!(tag, attach::S_EXIT);
        let (text, tag, _) = read_view_until_end(&mut resumed).await;
        assert_eq!(String::from_utf8_lossy(&text), "D\nNEW\n");
        assert_eq!(tag, attach::S_EXIT);
        finished(now_task).await;
        finished(resumed_task).await;
    }

    /// A protocol-0 client that asks for an offset gets it too, in plain
    /// output frames.
    #[tokio::test]
    async fn a_legacy_attach_honors_since() {
        let session = TestSession::new("legacy-since", None);
        session.hub.broadcast(b"abcdef");
        let (mut client, task) = session.attach(Some(3), 0);
        let (tag, payload) = next_frame(&mut client).await;
        assert_eq!((tag, payload.as_slice()), (attach::S_OUTPUT, &b"def"[..]));
        session.exit(0);
        assert_eq!(next_frame(&mut client).await.0, attach::S_EXIT);
        finished(task).await;
    }

    /// A client frame header announcing more than the limit closes the
    /// connection instead of allocating the payload; the session keeps
    /// serving.
    #[tokio::test]
    async fn an_oversized_client_frame_closes_the_attach() {
        use tokio::io::AsyncWriteExt;
        let session = TestSession::new("frame-limit", None);
        let (mut client, task) = session.attach(None, 1);
        assert_eq!(next_frame(&mut client).await.0, attach::S_READY);
        client
            .write_all(&[attach::C_INPUT, 0xff, 0xff, 0xff, 0xff])
            .await
            .unwrap();
        let end = tokio::time::timeout(Duration::from_secs(5), attach::read_frame(&mut client))
            .await
            .expect("the connection stays open")
            .unwrap();
        assert!(end.is_none(), "unexpected frame {end:?}");
        finished(task).await;
        // A new client is still served.
        let (mut next, next_task) = session.attach(None, 1);
        assert_eq!(next_frame(&mut next).await.0, attach::S_READY);
        session.exit(0);
        assert_eq!(next_frame(&mut next).await.0, attach::S_EXIT);
        finished(next_task).await;
    }

    /// A request line longer than the limit is not read to its end: the
    /// connection is closed without a response.
    #[tokio::test]
    async fn an_oversized_request_line_closes_the_connection() {
        use tokio::io::AsyncWriteExt;
        let session = TestSession::new("line-limit", None);
        let (client, server) = UnixStream::pair().unwrap();
        let task = tokio::spawn(handle_conn(server, session.handle.clone()));
        let (mut rd, mut wr) = client.into_split();
        let writer = tokio::spawn(async move {
            let chunk = vec![b'a'; 1 << 20];
            for _ in 0..=(super::MAX_REQUEST_LINE >> 20) {
                if wr.write_all(&chunk).await.is_err() {
                    return;
                }
            }
        });
        let mut response = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(20), rd.read_to_end(&mut response))
            .await
            .expect("the connection is closed");
        // Closed with unread input, the connection may be reset.
        if let Err(error) = read {
            assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset, "{error}");
        }
        assert!(response.is_empty());
        task.await.unwrap().unwrap();
        writer.await.unwrap();
    }

    /// A kill queued behind slow lifecycle work is answered when the main
    /// loop gets to it, not failed after a short fixed timeout.
    #[tokio::test(start_paused = true)]
    async fn a_slow_kill_confirmation_is_still_reported() {
        let mut session = TestSession::new("slow-kill", None);
        let (action_tx, mut action_rx) = mpsc::unbounded_channel();
        session.handle.action_tx = action_tx;
        let main_loop = tokio::spawn(async move {
            if let Some(super::LoopMessage::Kill { reply, .. }) = action_rx.recv().await {
                tokio::time::sleep(Duration::from_secs(12)).await;
                let _ = reply.send(Ok(serde_json::json!({ "killed": true })));
            }
        });
        let (_flushed_tx, flushed_rx) = tokio::sync::oneshot::channel();
        let data = dispatch(Request::Kill, &session.handle, Some(flushed_rx))
            .await
            .unwrap();
        assert_eq!(data, serde_json::json!({ "killed": true }));
        main_loop.await.unwrap();
    }

    /// Every one-shot request's client deadline covers the worker's own
    /// bound for it.
    #[test]
    fn reply_timeouts_cover_the_worker_bounds() {
        use super::{FINISH_WAIT, LIFECYCLE_REPLY_BOUND, SEND_TIMEOUT};
        assert!(Request::Kill.reply_timeout() > LIFECYCLE_REPLY_BOUND + FINISH_WAIT);
        assert!(Request::Restart.reply_timeout() > LIFECYCLE_REPLY_BOUND + FINISH_WAIT);
        let send = Request::Send {
            text: String::new(),
            newline: true,
        };
        assert!(send.reply_timeout() > SEND_TIMEOUT);
        let keyed = Request::SendKeyed {
            text: String::new(),
            newline: true,
            key: "k".into(),
        };
        assert!(keyed.reply_timeout() > super::KEYED_WAIT + SEND_TIMEOUT);
        assert!(super::KEYED_WAIT > SEND_TIMEOUT);
        assert!(Request::Status.reply_timeout() >= Duration::from_secs(5));
        // The figures docs/concepts.md gives.
        let secs = |r: &Request| r.reply_timeout().as_secs();
        assert_eq!(secs(&Request::Status), 10);
        assert_eq!(secs(&send), 15);
        assert_eq!(secs(&keyed), 22);
        assert_eq!(secs(&Request::Kill), 45);
    }

    /// A keyed send waits for another send of the same key only up to
    /// `KEYED_WAIT`, then fails without writing (not recorded), so its
    /// worst case stays within the client's deadline.
    #[tokio::test]
    async fn a_keyed_send_stops_waiting_for_its_key() {
        let session = TestSession::new("send-key-wait", None);
        let _held = match session.handle.send_keys.claim("k") {
            crate::send_keys::Claim::Owner(claim) => claim,
            _ => panic!("a fresh key is free"),
        };
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let response = send_keyed(&session.handle, "hi".into(), true, "k").await;
        let waited = started.elapsed();
        assert!(waited >= super::KEYED_WAIT, "{waited:?}");
        assert!(
            waited < super::KEYED_WAIT + Duration::from_secs(1),
            "{waited:?}"
        );
        assert!(!response.ok);
        assert!(response.data.is_null(), "recorded: {:?}", response.data);
        let error = response.error.unwrap();
        assert!(error.contains("nothing was written"), "{error}");
    }

    /// A request line over the worker's limit is refused by the client
    /// before anything is sent.
    #[test]
    fn an_oversized_request_is_refused_before_sending() {
        let text = "x".repeat(super::MAX_REQUEST_LINE as usize);
        let error = Request::Send {
            text,
            newline: true,
        }
        .to_line()
        .unwrap_err();
        assert!(error.is::<super::RequestTooLarge>(), "{error:#}");
        let line = Request::Status.to_line().unwrap();
        assert_eq!(line.last(), Some(&b'\n'));
    }

    /// A connection that never sends its request line is dropped.
    #[tokio::test(start_paused = true)]
    async fn a_connection_without_a_request_is_dropped() {
        let session = TestSession::new("request-timeout", None);
        let (mut client, server) = UnixStream::pair().unwrap();
        let task = tokio::spawn(handle_conn(server, session.handle.clone()));
        let mut buf = [0u8; 1];
        let read = client.read(&mut buf).await.unwrap();
        assert_eq!(read, 0);
        task.await.unwrap().unwrap();
    }

    /// Once the main loop has stopped taking requests, kill and restart report
    /// that the session finished instead of an internal error.
    #[tokio::test]
    async fn requests_after_the_main_loop_ended_get_the_race_error() {
        use super::{Handle, Request, dispatch};
        use crate::pane::{OutputHub, Pane};
        use crate::session::{self, State, Status};
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::{oneshot, watch};

        let root = std::env::temp_dir().join(format!(
            "babysit-late-request-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let bs = Babysit::new(&root);
        std::fs::create_dir_all(bs.session_dir("s")).unwrap();
        session::write_status(
            &bs,
            "s",
            &Status {
                state: State::Exited,
                child_pid: None,
                exit_code: Some(0),
                last_change: chrono::Utc::now(),
            },
        )
        .await
        .unwrap();
        let pane = Arc::new(
            Pane::spawn(&["true".into()], 24, 80, &[], None, OutputHub::new(), false).unwrap(),
        );
        let (action_tx, action_rx) = mpsc::unbounded_channel();
        drop(action_rx);
        let (_exit_tx, exit_rx) = watch::channel(None);
        let handle = Handle::new(
            bs,
            "s".into(),
            pane,
            action_tx,
            OutputHub::new(),
            exit_rx,
            Arc::new(watch::channel(0).0),
            Arc::new(AtomicUsize::new(0)),
            None,
        );
        for request in [Request::Kill, Request::Restart] {
            let (_flushed_tx, flushed_rx) = oneshot::channel();
            let error = dispatch(request, &handle, Some(flushed_rx))
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("session finished before"),
                "{error:#}"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tail_respects_trailing_newline() {
        // 3 logical lines + trailing newline: tail 2 keeps the last two.
        assert_eq!(last_n_lines("a\nb\nc\n", 2), "b\nc\n");
        assert_eq!(last_n_lines("a\nb\nc\n", 1), "c\n");
    }

    #[test]
    fn tail_without_trailing_newline() {
        assert_eq!(last_n_lines("a\nb\nc", 2), "b\nc");
    }

    #[test]
    fn tail_larger_than_available_returns_all() {
        assert_eq!(last_n_lines("a\nb\n", 10), "a\nb\n");
    }

    #[test]
    fn tail_zero_is_empty() {
        assert_eq!(last_n_lines("a\nb\n", 0), "");
    }

    #[test]
    fn tail_empty_input() {
        assert_eq!(last_n_lines("", 5), "");
    }
}
