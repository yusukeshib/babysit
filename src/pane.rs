//! A `Pane` wraps a PTY pair, the child process, and the threads that
//! ferry bytes between the master fd and attached clients.
//!
//! Output bytes from the PTY are tee'd to a log file and fanned out through
//! an `OutputHub` to any attached clients. They are also fed into a `vt100`
//! virtual-terminal parser so `babysit screenshot` can render the current
//! on-screen grid (the client's own terminal still renders the live bytes
//! directly for `attach`).

use crate::cli::ShotFormat;
use anyhow::{Context, Result};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, NativePtySystem, PtySize, PtySystem};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// Maximum bytes of recent PTY output retained for replay to a freshly
/// attached client, so attaching shows the current screen/context. Older
/// output is still on disk in the session log.
pub(crate) const BACKLOG_CAP: usize = 1 << 20; // 1 MiB

/// Maximum bytes queued for one client that is not keeping up. Past this the
/// client lags: its queue is dropped and it must catch up from the log (or
/// be disconnected), so a stalled client never grows the worker's memory.
pub const CLIENT_QUEUE_CAP: usize = 4 << 20; // 4 MiB

/// Fans PTY output out to attached clients and keeps a bounded backlog so a
/// newly attached client can be caught up. The backlog and client list share
/// one lock, so `subscribe` snapshots the backlog and registers atomically —
/// a client sees the backlog then live output with no gap and no duplicate.
#[derive(Default)]
pub struct OutputHub {
    inner: Mutex<HubInner>,
    /// Signalled when the state of output capture changes (a log write
    /// failed, or capture stopped for good), so the worker can record it.
    capture_changed: tokio::sync::Notify,
}

/// One output chunk and its absolute offset in the raw log. The bytes are
/// shared by every client queue that holds the chunk.
#[derive(Clone, Debug)]
pub struct OutputChunk {
    pub offset: u64,
    pub data: Arc<[u8]>,
}

impl OutputChunk {
    /// The offset just past this chunk.
    pub fn end(&self) -> u64 {
        self.offset + self.data.len() as u64
    }
}

pub struct ResumeSubscription {
    pub output: OutputReceiver,
    pub snapshot_end: u64,
    pub backlog: Option<OutputChunk>,
}

/// The state of output capture to `output.log`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureProblem {
    /// Writing failed at `offset`. The missing output is still in the
    /// in-memory backlog and is written as soon as writes succeed again.
    Failing { offset: u64, error: String },
    /// Writing failed for longer than the backlog covers: the log ends at
    /// `offset` and later output is not captured.
    Stopped { offset: u64, error: String },
}

impl std::fmt::Display for CaptureProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failing { offset, error } => write!(
                f,
                "writing the output log failed at byte {offset} ({error}); \
                 babysit retries from its in-memory backlog"
            ),
            Self::Stopped { offset, error } => write!(
                f,
                "output capture stopped at byte {offset} ({error}); \
                 later output is missing from the output log"
            ),
        }
    }
}

#[derive(Default)]
struct HubInner {
    backlog: VecDeque<u8>,
    backlog_start: u64,
    next_offset: u64,
    /// Whether `configure_log` already ran: offsets are fixed from then on,
    /// so a later call (a restart) must not reopen or re-measure the log.
    log_configured: bool,
    log: Option<File>,
    /// Offset up to which the log holds the output. Equal to `next_offset`
    /// while capture is healthy; behind it after a failed write.
    log_end: u64,
    timestamps: Option<File>,
    capture_problem: Option<CaptureProblem>,
    clients: Vec<Arc<ClientQueue>>,
}

impl HubInner {
    /// True when the log holds every byte before `end`.
    fn log_covers(&self, end: u64) -> bool {
        self.log_configured
            && self.log_end >= end
            && !matches!(self.capture_problem, Some(CaptureProblem::Stopped { .. }))
    }

    /// Write output to the log. `data` (already in the backlog) starts at
    /// `offset`. After a failed write the log falls behind; each later call
    /// first writes the missing range from the backlog, so the log stays an
    /// exact copy of the stream. Returns true if the capture state changed.
    fn capture(&mut self, offset: u64, data: &[u8], timestamp: u64) -> bool {
        let Some(log) = self.log.as_mut() else {
            return false;
        };
        let result = if self.log_end == offset {
            write_tracking(log, data, &mut self.log_end)
        } else if self.log_end >= self.backlog_start {
            let skip = (self.log_end - self.backlog_start) as usize;
            let (front, back) = self.backlog.as_slices();
            let result = if skip < front.len() {
                write_tracking(log, &front[skip..], &mut self.log_end)
            } else {
                Ok(())
            };
            result.and_then(|()| {
                let skip = skip.saturating_sub(front.len());
                write_tracking(log, &back[skip..], &mut self.log_end)
            })
        } else {
            // The missing range already left the backlog: give up for good.
            let error = match self.capture_problem.take() {
                Some(CaptureProblem::Failing { error, .. }) => error,
                _ => "the output log fell behind".into(),
            };
            self.capture_problem = Some(CaptureProblem::Stopped {
                offset: self.log_end,
                error,
            });
            self.log = None;
            self.timestamps = None;
            return true;
        };
        match result {
            Ok(()) => {
                let recovered = self.capture_problem.take().is_some();
                if !recovered && let Some(timestamps) = self.timestamps.as_mut() {
                    // Format first so an unbuffered file does not write each
                    // fragment.
                    let row = format!("[{offset},{},{timestamp}]\n", data.len());
                    if timestamps.write_all(row.as_bytes()).is_err() {
                        // Metadata is optional: never interrupt raw capture
                        // or delivery.
                        self.timestamps = None;
                    }
                }
                recovered
            }
            Err(error) => {
                // Timestamps are optional metadata; rows for the missing
                // range would be wrong, so stop recording them.
                self.timestamps = None;
                let first = self.capture_problem.is_none();
                self.capture_problem = Some(CaptureProblem::Failing {
                    offset: self.log_end,
                    error: error.to_string(),
                });
                first
            }
        }
    }
}

/// Write all of `data`, advancing `end` by every byte the file accepted, so a
/// partial write before an error is accounted for.
fn write_tracking(file: &mut File, mut data: &[u8], end: &mut u64) -> std::io::Result<()> {
    while !data.is_empty() {
        match file.write(data) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                *end += n as u64;
                data = &data[n..];
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// One client's queue of output chunks, bounded by [`CLIENT_QUEUE_CAP`].
#[derive(Default)]
struct ClientQueue {
    state: Mutex<QueueState>,
    ready: tokio::sync::Notify,
}

#[derive(Default)]
struct QueueState {
    chunks: VecDeque<OutputChunk>,
    bytes: usize,
    lagged: bool,
    closed: bool,
}

impl ClientQueue {
    /// Queue a chunk. False when the client is gone or has just lagged: the
    /// hub then stops feeding it.
    fn push(&self, chunk: &OutputChunk) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if state.closed {
            return false;
        }
        let keep = if state.bytes + chunk.data.len() > CLIENT_QUEUE_CAP {
            state.lagged = true;
            state.chunks = VecDeque::new();
            state.bytes = 0;
            false
        } else {
            state.bytes += chunk.data.len();
            state.chunks.push_back(chunk.clone());
            true
        };
        drop(state);
        self.ready.notify_one();
        keep
    }
}

/// What a client's output receiver yields.
#[derive(Debug)]
pub enum Received {
    Chunk(OutputChunk),
    /// The client fell more than [`CLIENT_QUEUE_CAP`] bytes behind. Its queue
    /// was dropped and the hub no longer feeds it; output from the end of the
    /// last chunk it received on is only in the log.
    Lagged,
}

/// The receiving end of a client's bounded output queue.
pub struct OutputReceiver {
    queue: Arc<ClientQueue>,
}

impl OutputReceiver {
    /// The next queued item, if any. A lagged receiver keeps returning
    /// `Lagged`.
    pub fn try_recv(&mut self) -> Option<Received> {
        let mut state = self.queue.state.lock().ok()?;
        if state.lagged {
            return Some(Received::Lagged);
        }
        let chunk = state.chunks.pop_front()?;
        state.bytes -= chunk.data.len();
        Some(Received::Chunk(chunk))
    }

    /// Wait for the next item. Cancel-safe: nothing is consumed unless it is
    /// returned.
    pub async fn recv(&mut self) -> Received {
        loop {
            let queue = self.queue.clone();
            let ready = queue.ready.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            if let Some(item) = self.try_recv() {
                return item;
            }
            ready.await;
        }
    }

    /// Resolves once this receiver has lagged, for a consumer that is busy
    /// with something else (a blocked write) and must still notice.
    pub async fn lagged(&self) {
        loop {
            let ready = self.queue.ready.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            if self.queue.state.lock().map_or(true, |state| state.lagged) {
                return;
            }
            ready.await;
        }
    }
}

impl Drop for OutputReceiver {
    fn drop(&mut self) {
        if let Ok(mut state) = self.queue.state.lock() {
            state.closed = true;
            state.chunks = VecDeque::new();
            state.bytes = 0;
        }
    }
}

impl OutputHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Configure the append-only log once. All output readers write through
    /// the hub so pipe-mode stdout/stderr have one total order and offsets map
    /// exactly to bytes in the persisted log. Later calls (restarts) keep the
    /// existing capture and its offsets.
    pub fn configure_log(&self, path: &Path) -> std::io::Result<()> {
        let mut g = self
            .inner
            .lock()
            .map_err(|_| std::io::Error::other("output hub poisoned"))?;
        if !g.log_configured {
            let file = OpenOptions::new().create(true).append(true).open(path)?;
            g.next_offset = file.metadata()?.len();
            g.backlog_start = g.next_offset;
            g.log_end = g.next_offset;
            // An empty raw log starts a new capture; otherwise preserve the
            // append-only metadata history. Missing coverage is valid.
            g.timestamps = OpenOptions::new()
                .create(true)
                .write(true)
                .append(g.next_offset != 0)
                .truncate(g.next_offset == 0)
                .open(path.with_extension("timestamps.jsonl"))
                .ok();
            g.log = Some(file);
            g.log_configured = true;
        }
        Ok(())
    }

    /// Append a chunk to the log/backlog and push it to every attached client.
    pub fn broadcast(&self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let Ok(mut g) = self.inner.lock() else {
            return;
        };
        let offset = g.next_offset;
        g.next_offset = g.next_offset.saturating_add(data.len() as u64);
        g.backlog.extend(data);
        let overflow = g.backlog.len().saturating_sub(BACKLOG_CAP);
        if overflow > 0 {
            g.backlog.drain(..overflow);
            g.backlog_start = g.backlog_start.saturating_add(overflow as u64);
        }
        if g.capture(offset, data, now_ms()) {
            self.capture_changed.notify_one();
        }
        if !g.clients.is_empty() {
            let chunk = OutputChunk {
                offset,
                data: Arc::from(data),
            };
            g.clients.retain(|client| client.push(&chunk));
        }
    }

    /// Make the log reject writes (a read-only handle), as a full disk would.
    #[cfg(test)]
    pub(crate) fn break_log_for_test(&self, path: &Path) {
        self.inner.lock().unwrap().log = Some(File::open(path).unwrap());
    }

    /// Undo [`break_log_for_test`](Self::break_log_for_test).
    #[cfg(test)]
    pub(crate) fn repair_log_for_test(&self, path: &Path) {
        self.inner.lock().unwrap().log = Some(OpenOptions::new().append(true).open(path).unwrap());
    }

    /// End capture: one last attempt to write output still missing from the
    /// log; if that fails too, capture stops there. Returns the remaining
    /// problem, if any.
    pub fn finish_capture(&self) -> Option<CaptureProblem> {
        let mut g = self.inner.lock().ok()?;
        if matches!(g.capture_problem, Some(CaptureProblem::Failing { .. })) {
            let end = g.next_offset;
            g.capture(end, &[], now_ms());
            if let Some(CaptureProblem::Failing { offset, error }) = g.capture_problem.take() {
                g.capture_problem = Some(CaptureProblem::Stopped { offset, error });
                g.log = None;
            }
        }
        g.capture_problem.clone()
    }

    /// The current problem with output capture, if any.
    pub fn capture_problem(&self) -> Option<CaptureProblem> {
        self.inner.lock().ok()?.capture_problem.clone()
    }

    /// Wait until the capture state may have changed (see
    /// [`capture_problem`](Self::capture_problem)).
    pub async fn capture_changed(&self) {
        self.capture_changed.notified().await;
    }

    fn register(g: &mut HubInner, backlog: Option<OutputChunk>) -> OutputReceiver {
        let queue = Arc::new(ClientQueue::default());
        if let Some(chunk) = backlog
            && let Ok(mut state) = queue.state.lock()
        {
            state.bytes = chunk.data.len();
            state.chunks.push_back(chunk);
        }
        g.clients.push(queue.clone());
        OutputReceiver { queue }
    }

    fn backlog_chunk(g: &HubInner) -> Option<OutputChunk> {
        (!g.backlog.is_empty()).then(|| OutputChunk {
            offset: g.backlog_start,
            data: g.backlog.iter().copied().collect::<Vec<u8>>().into(),
        })
    }

    /// Register a client that receives the bounded backlog (queued first),
    /// then live output.
    pub fn subscribe(&self) -> OutputReceiver {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let backlog = Self::backlog_chunk(&g);
        Self::register(&mut g, backlog)
    }

    /// Atomically capture the current end and subscribe to subsequent chunks.
    /// A fresh client also receives the bounded backlog with its true offset;
    /// resumed clients replay the older range from output.log before draining
    /// the queued live receiver. Resuming before the current end needs a log
    /// that holds that range.
    pub fn subscribe_resumable(&self, since: Option<u64>) -> Result<ResumeSubscription> {
        let mut g = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("output hub poisoned"))?;
        if since.is_some_and(|offset| offset > g.next_offset) {
            anyhow::bail!("resume offset is beyond output end");
        }
        let snapshot_end = g.next_offset;
        if since.is_some_and(|offset| offset < snapshot_end) && !g.log_covers(snapshot_end) {
            match &g.capture_problem {
                Some(problem) => {
                    anyhow::bail!("output log is unavailable for resume: {problem}")
                }
                None => anyhow::bail!("output log is unavailable for resume"),
            }
        }
        let backlog = if since.is_none() {
            Self::backlog_chunk(&g)
        } else {
            None
        };
        let output = Self::register(&mut g, None);
        Ok(ResumeSubscription {
            output,
            snapshot_end,
            backlog,
        })
    }
}

/// How many input writes may wait for the command to read its stdin. Senders
/// wait (asynchronously) for room, which pushes back on attached clients.
const INPUT_QUEUE: usize = 16;

/// One write to the command's stdin, done by the pane's input thread.
struct InputRequest {
    data: InputData,
    /// Where the outcome goes, for writers that wait for it (`send`).
    reply: Option<tokio::sync::oneshot::Sender<InputOutcome>>,
    /// Progress of a waited-for write ([`INPUT_QUEUED`], [`INPUT_WRITING`],
    /// [`INPUT_CANCELLED`]), shared with the waiting writer so it can tell
    /// whether any byte may have been written when it gives up.
    progress: Option<Arc<AtomicU8>>,
}

/// What an [`InputRequest`] asks the input thread to do.
enum InputData {
    /// Write these bytes.
    Bytes(Vec<u8>),
    /// End the command's input (see [`Pane::end_input`]).
    End,
}

/// How the input thread ends the command's input.
enum InputEnd {
    /// Close the pipe: the command reads EOF, and later input fails.
    Close,
    /// Type the terminal's end-of-file character, read from the terminal's
    /// current settings through this duplicate of the PTY master.
    Terminal(Option<TerminalFd>),
}

#[cfg(unix)]
type TerminalFd = std::os::fd::OwnedFd;
#[cfg(not(unix))]
type TerminalFd = std::convert::Infallible;

/// The request waits in the queue; nothing of it has been written.
const INPUT_QUEUED: u8 = 0;
/// The input thread took the request and may have written part of it.
const INPUT_WRITING: u8 = 1;
/// The waiting writer gave up: the input thread discards what is left.
const INPUT_CANCELLED: u8 = 2;

/// What the input thread reports for a waited-for write.
struct InputOutcome {
    result: std::io::Result<()>,
    /// Bytes handed to the command before the write finished or failed.
    written: usize,
}

/// Why [`Pane::send_input`] failed, and whether any of its bytes may have
/// reached the command.
#[derive(Debug)]
pub struct InputError {
    message: String,
    may_have_written: bool,
}

impl InputError {
    /// False only when none of the bytes was written (the input was closed
    /// before the first byte, or the write never started), so the same input
    /// can be sent again without duplicating any of it.
    pub fn may_have_written(&self) -> bool {
        self.may_have_written
    }

    fn closed(may_have_written: bool) -> Self {
        Self {
            message: "the command's input is closed".into(),
            may_have_written,
        }
    }
}

impl std::fmt::Display for InputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for InputError {}

pub struct Pane {
    /// Queue of writes to the command's stdin. A dedicated thread owns the
    /// blocking PTY master / pipe writer, so a command that does not read its
    /// input never blocks the async runtime.
    input: tokio::sync::mpsc::Sender<InputRequest>,
    /// PTY master, used for resizing. `None` in no-tty (pipe) mode.
    master: Option<Mutex<Box<dyn MasterPty + Send>>>,
    /// Independent signaller for the child. Kept separate from the child
    /// handle (which the wait thread holds locked for the entire duration of
    /// its blocking `wait()`) so termination never has to contend with it.
    /// On Unix we prefer signaling the isolated child process group via `pid`;
    /// this remains the cross-platform fallback.
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    /// OS process id of the child, if known. On Unix the child is also the
    /// leader of an isolated process group, so descendants can be terminated
    /// together instead of leaking after their parent exits.
    pub pid: Option<u32>,
    /// Latest known exit status, set by the wait thread when the child exits.
    pub exit_status: Arc<Mutex<Option<ExitInfo>>>,
    /// Notified once when the child exits, so async callers can `await` it.
    pub exit_notify: Arc<tokio::sync::Notify>,
    /// Notified once the reader thread has drained all PTY output (to stdout
    /// and the log) and seen EOF. Lets shutdown wait for the final bytes
    /// instead of racing `process::exit` against the last flush.
    pub reader_done: Arc<tokio::sync::Notify>,
    /// Virtual terminal: every output byte is fed here so we can render the
    /// current visible screen for `babysit screenshot`.
    screen: Arc<Mutex<vt100::Parser>>,
    /// Output activity counters, updated by the reader thread(s).
    activity: Arc<Activity>,
}

/// Cheap, lock-free probes for "has output changed?" and "how long since the
/// last output?", shared with the reader thread(s).
///
/// * `seq` increments on every output chunk, so an agent can poll `status`
///   and tell whether the screen moved without re-fetching a screenshot. It
///   is bumped while the screen lock is held, after the chunk was processed,
///   so a screenshot stamped with `seq` N always contains chunk N.
/// * `last_ms` is the epoch-millis timestamp of the most recent output (seeded
///   at spawn), so the worker can enforce an idle timeout.
pub struct Activity {
    pub seq: AtomicU64,
    pub last_ms: AtomicU64,
}

fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The context of a failure to start the command itself (finding and
/// executing the program), as opposed to babysit's own setup around it (the
/// log, the PTY), so callers can tell them apart with `downcast_ref`.
#[derive(Debug)]
pub struct StartError(String);

impl StartError {
    fn new(cmd: &[String]) -> Self {
        Self(format!("spawning {cmd:?}"))
    }
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ExitInfo {
    pub code: Option<i32>,
    /// True if the process was terminated by a signal.
    pub signaled: bool,
}

impl Pane {
    /// Spawn `cmd[0]` with `cmd[1..]` as arguments. With `tty` it runs inside
    /// a fresh PTY of the given size (so interactive programs behave); without
    /// it the process is run with plain pipes (so programs that detect a
    /// non-tty emit clean, line-oriented output). Output is fanned out through
    /// `hub` to attached clients and tee'd to `output_log` if provided.
    pub fn spawn(
        cmd: &[String],
        rows: u16,
        cols: u16,
        extra_env: &[(String, String)],
        output_log: Option<&Path>,
        hub: Arc<OutputHub>,
        tty: bool,
    ) -> Result<Self> {
        anyhow::ensure!(!cmd.is_empty(), "empty command");

        // Open the log before the command starts: a command must never run
        // without the capture its session promises.
        if let Some(path) = output_log {
            hub.configure_log(path)
                .with_context(|| format!("opening output log {}", path.display()))?;
        }

        // Each backend yields: the child handle, a writer for its stdin, an
        // optional PTY master (for resize), and one or more output readers.
        let child: Box<dyn portable_pty::Child + Send + Sync>;
        let writer: Box<dyn Write + Send>;
        // A PTY translates the command's `\n` to `\r\n` (ONLCR); pipes do not,
        // so the virtual terminal does that for pipe output itself.
        let translate_newlines = !tty;
        let master: Option<Mutex<Box<dyn MasterPty + Send>>>;
        let input_end: InputEnd;
        let mut readers: Vec<Box<dyn Read + Send>> = Vec::new();

        if tty {
            let pty_system = NativePtySystem::default();
            let pair = pty_system
                .openpty(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .context("openpty failed")?;

            let mut builder = CommandBuilder::new(&cmd[0]);
            for arg in &cmd[1..] {
                builder.arg(arg);
            }
            if let Ok(cwd) = std::env::current_dir() {
                builder.cwd(cwd);
            }
            for (k, v) in extra_env {
                builder.env(k, v);
            }
            builder.env_remove(crate::run::WORKER_ENV_VAR);

            let spawned = pair
                .slave
                .spawn_command(builder)
                .with_context(|| StartError::new(cmd))?;
            // Drop slave — the child has it. Keeping it open in the parent
            // prevents EOF on master read when the child exits.
            drop(pair.slave);

            let io = pair
                .master
                .try_clone_reader()
                .context("cloning PTY reader")
                .and_then(|reader| {
                    Ok((
                        reader,
                        pair.master.take_writer().context("taking PTY writer")?,
                    ))
                });
            let (reader, pty_writer) = match io {
                Ok(io) => io,
                Err(error) => {
                    discard_child(spawned);
                    return Err(error);
                }
            };
            readers.push(reader);
            writer = pty_writer;
            input_end = InputEnd::Terminal(terminal_fd(&*pair.master));
            master = Some(Mutex::new(pair.master));
            child = spawned;
        } else {
            use std::process::Stdio;
            // Without the worker's private environment and stray descriptors.
            let mut c = crate::run::child_command(&cmd[0]);
            c.args(&cmd[1..]);
            if let Ok(cwd) = std::env::current_dir() {
                c.current_dir(cwd);
            }
            for (k, v) in extra_env {
                c.env(k, v);
            }
            c.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            // PTY children call setsid() inside portable-pty. Pipe-mode
            // children need equivalent isolation before we can safely signal
            // their process group without also signaling this supervisor.
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                c.process_group(0);
            }
            let mut spawned = c.spawn().with_context(|| StartError::new(cmd))?;
            let stdio = (
                spawned.stdin.take(),
                spawned.stdout.take(),
                spawned.stderr.take(),
            );
            // portable_pty implements Child/ChildKiller for std::process::Child,
            // so the wait/kill machinery below is identical to the PTY path.
            let spawned: Box<dyn portable_pty::Child + Send + Sync> = Box::new(spawned);
            let (Some(stdin), Some(stdout), Some(stderr)) = stdio else {
                discard_child(spawned);
                anyhow::bail!("taking the child's stdio");
            };
            writer = Box::new(stdin);
            input_end = InputEnd::Close;
            readers.push(Box::new(stdout));
            readers.push(Box::new(stderr));
            master = None;
            child = spawned;
        }

        // Grab an independent killer + the pid up front, before `child` is
        // moved behind a mutex the wait thread will hold while blocked.
        let killer = child.clone_killer();
        let pid = child.process_id();

        let exit_status: Arc<Mutex<Option<ExitInfo>>> = Arc::new(Mutex::new(None));
        let exit_notify = Arc::new(tokio::sync::Notify::new());
        let reader_done = Arc::new(tokio::sync::Notify::new());
        // Nothing below can fail: the command is supervised from here on.
        // Virtual terminal sized to the PTY (no scrollback: a screenshot is a
        // single visible frame). Kept in sync with the PTY via `resize`.
        let screen = Arc::new(Mutex::new(vt100::Parser::new(rows, cols, 0)));
        // Seed `last_ms` at spawn so idle time is measured from start, not from
        // the first byte of output.
        let activity = Arc::new(Activity {
            seq: AtomicU64::new(0),
            last_ms: AtomicU64::new(now_ms()),
        });

        let input = spawn_input_writer(writer, input_end);
        // One reader thread per output stream (PTY: 1; pipe: stdout + stderr).
        // `reader_done` fires when the last of them drains and sees EOF.
        let remaining = Arc::new(AtomicUsize::new(readers.len()));
        for reader in readers {
            spawn_output_reader(
                reader,
                hub.clone(),
                screen.clone(),
                activity.clone(),
                remaining.clone(),
                reader_done.clone(),
                translate_newlines,
                // The worker is the terminal of a PTY session and answers its
                // status queries (see `termquery`). Pipes have no terminal.
                // Weak, so the reader does not keep the command's stdin open.
                tty.then(|| input.downgrade()),
            );
        }

        let child = Arc::new(Mutex::new(child));

        // Wait thread: capture exit status when the child finishes and
        // wake any awaiter.
        {
            let child = child.clone();
            let exit_status = exit_status.clone();
            let exit_notify = exit_notify.clone();
            thread::spawn(move || {
                let status = {
                    let mut guard = child.lock().unwrap();
                    guard.wait()
                };
                let info = match status {
                    Ok(s) => {
                        // portable_pty reports signal termination via
                        // `signal()`; the numeric `exit_code()` is a
                        // placeholder (1) in that case, so don't surface it.
                        let signaled = s.signal().is_some();
                        ExitInfo {
                            code: if signaled {
                                None
                            } else {
                                s.exit_code().try_into().ok()
                            },
                            signaled,
                        }
                    }
                    Err(_) => ExitInfo {
                        code: None,
                        signaled: true,
                    },
                };
                if let Ok(mut g) = exit_status.lock() {
                    *g = Some(info);
                }
                exit_notify.notify_waiters();
                // Also notify any future awaiter (notify_one stays armed
                // until consumed, unlike notify_waiters).
                exit_notify.notify_one();
            });
        }

        Ok(Self {
            input,
            master,
            killer: Mutex::new(killer),
            pid,
            exit_status,
            exit_notify,
            reader_done,
            screen,
            activity,
        })
    }

    /// The byte that ends a line typed with `send`: what a terminal sends for
    /// Enter (CR) in a PTY session, which the PTY turns into LF for programs
    /// that read lines (ICRNL) and which full-screen TUIs and the Windows
    /// console read as Enter; LF for plain pipes, which have no terminal.
    pub fn enter(&self) -> u8 {
        if self.master.is_some() { b'\r' } else { b'\n' }
    }

    /// Queue raw bytes (typed characters from an attached client) for the
    /// command's stdin without waiting for the write. Waits only while the
    /// input queue is full, which pushes back on the client. Write errors are
    /// not reported: a keystroke has nobody to report to.
    pub async fn queue_input(&self, bytes: Vec<u8>) {
        let _ = self
            .input
            .send(InputRequest {
                data: InputData::Bytes(bytes),
                reply: None,
                progress: None,
            })
            .await;
    }

    /// End the command's input after the input already queued, as the end of
    /// a file redirected to its stdin would. A pipe session's stdin is
    /// closed, so later input fails. A PTY session gets the terminal's
    /// end-of-file character (VEOF, normally Ctrl-D) as if typed, after a
    /// newline when the last line written has none. It is sent whatever the
    /// terminal mode, so a line editor in raw mode (bash's readline) sees
    /// Ctrl-D on an empty line and ends too; the terminal stays open for
    /// later input.
    pub async fn end_input(&self) {
        let _ = self
            .input
            .send(InputRequest {
                data: InputData::End,
                reply: None,
                progress: None,
            })
            .await;
    }

    /// Write `bytes` to the command's stdin as one unit (no other input is
    /// interleaved) and wait up to `timeout` for the write to finish. Fails
    /// when the command closed its input, or when it does not read it within
    /// `timeout`; the part not yet written is then discarded. The error tells
    /// whether any byte may have been written ([`InputError::may_have_written`]).
    pub async fn send_input(
        &self,
        bytes: Vec<u8>,
        timeout: Duration,
    ) -> std::result::Result<(), InputError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let (reply, outcome) = tokio::sync::oneshot::channel();
        let progress = Arc::new(AtomicU8::new(INPUT_QUEUED));
        let request = InputRequest {
            data: InputData::Bytes(bytes),
            reply: Some(reply),
            progress: Some(progress.clone()),
        };
        let timed_out = |may_have_written| InputError {
            message: format!(
                "timed out after {:.1}s writing to the command's input: it is not \
                 reading its stdin, so the text was not (fully) delivered",
                timeout.as_secs_f64()
            ),
            may_have_written,
        };
        // Waiting for room in the queue: the request is not queued yet.
        match tokio::time::timeout_at(deadline, self.input.send(request)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(InputError::closed(false)),
            Err(_) => return Err(timed_out(false)),
        }
        match tokio::time::timeout_at(deadline, outcome).await {
            Ok(Ok(InputOutcome { result: Ok(()), .. })) => Ok(()),
            Ok(Ok(InputOutcome {
                result: Err(error),
                written,
            })) => Err(InputError {
                // One line: the control protocol reports only the top error.
                message: format!("writing to the command's input: {error}"),
                may_have_written: written > 0,
            }),
            // The input thread ended without reporting.
            Ok(Err(_)) => Err(InputError::closed(
                progress.load(Ordering::SeqCst) != INPUT_QUEUED,
            )),
            Err(_) => {
                // Cancel it; if the input thread had not taken it yet, it
                // never writes any of it.
                let previous = progress.swap(INPUT_CANCELLED, Ordering::SeqCst);
                Err(timed_out(previous != INPUT_QUEUED))
            }
        }
    }

    /// Resize the PTY (and its line discipline) to the given dimensions.
    /// No-op in no-tty (pipe) mode, which has no PTY.
    pub fn resize(&self, rows: u16, cols: u16) {
        if rows == 0 || cols == 0 {
            return;
        }
        if let Some(master) = &self.master
            && let Ok(m) = master.lock()
        {
            let _ = m.resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            });
        }
        // Keep the virtual terminal in lock-step with the PTY so screenshots
        // reflect the dimensions the program is actually drawing for.
        if let Ok(mut s) = self.screen.lock() {
            s.screen_mut().set_size(rows, cols);
        }
    }

    /// Render the current visible screen of the virtual terminal in the
    /// requested `format`. See `render_screen` for the output shape.
    /// `screen_seq` is read under the same lock as the screen, so the frame
    /// contains every chunk up to that sequence number.
    pub fn screenshot(&self, format: ShotFormat, trim: bool) -> serde_json::Value {
        match self.screen.lock() {
            Ok(p) => {
                let mut data = crate::render::render_screen(p.screen(), format, trim);
                if let serde_json::Value::Object(map) = &mut data {
                    map.insert("screen_seq".into(), self.screen_seq().into());
                }
                data
            }
            Err(_) => serde_json::json!({ "error": "screen lock poisoned" }),
        }
    }

    /// `Some(_)` once the child has exited.
    pub fn exit_info(&self) -> Option<ExitInfo> {
        self.exit_status.lock().ok().and_then(|g| *g)
    }

    /// Monotonic counter of output chunks seen so far. An agent can compare it
    /// across `status` polls to cheaply tell whether the screen has moved.
    pub fn screen_seq(&self) -> u64 {
        self.activity.seq.load(Ordering::Relaxed)
    }

    /// Milliseconds since the most recent output (or since spawn if none yet).
    pub fn idle_ms(&self) -> u64 {
        now_ms().saturating_sub(self.activity.last_ms.load(Ordering::Relaxed))
    }

    /// Ask the isolated process group to terminate gracefully. On Unix portable-pty's
    /// cloned killer only sends SIGHUP to the direct child and never escalates;
    /// signal the isolated process group ourselves so descendants receive it.
    pub fn kill(&self) -> Result<()> {
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            return signal_process_group(pid, nix::sys::signal::Signal::SIGHUP);
        }

        let mut killer = self
            .killer
            .lock()
            .map_err(|_| anyhow::anyhow!("child killer lock is poisoned"))?;
        killer.kill().context("signaling child")
    }

    /// True while any process remains in this command's isolated process
    /// group. A shell can exit after SIGHUP while another group member ignores
    /// it, so direct-child exit alone is not sufficient confirmation.
    pub fn process_group_alive(&self) -> Result<bool> {
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            use nix::errno::Errno;
            use nix::sys::signal::kill;
            use nix::unistd::Pid;
            return match kill(Pid::from_raw(-(pid as i32)), None) {
                Ok(()) | Err(Errno::EPERM) => Ok(true),
                Err(Errno::ESRCH) => Ok(false),
                Err(error) => Err(error).with_context(|| format!("probing process group {pid}")),
            };
        }

        Ok(self.exit_info().is_none())
    }

    /// Force the isolated process group to stop after graceful termination did
    /// not work. The caller must still wait for both direct-child exit and
    /// process-group disappearance before reporting success.
    pub fn force_kill(&self) -> Result<()> {
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            return signal_process_group(pid, nix::sys::signal::Signal::SIGKILL);
        }

        let mut killer = self
            .killer
            .lock()
            .map_err(|_| anyhow::anyhow!("child killer lock is poisoned"))?;
        killer.kill().context("force-killing child")
    }
}

/// Stop and reap a command whose supervision could not be set up, so it never
/// runs unsupervised. Kills its whole isolated process group where possible.
fn discard_child(mut child: Box<dyn portable_pty::Child + Send + Sync>) {
    #[cfg(unix)]
    if let Some(pid) = child.process_id() {
        let _ = signal_process_group(pid, nix::sys::signal::Signal::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Signal every process in the isolated process group `pid`.
///
/// `EPERM` means the group exists but none of its members could be
/// signalled. On macOS that is the normal state of a group whose remaining
/// members are all zombies (for example a `sleep` whose parent shell just
/// died, before anyone reaps it); elsewhere it means members that run as
/// another user. Neither is a failure to deliver the signal to a live member,
/// so it is not an error here: callers confirm termination by waiting for
/// the group to disappear (see [`Pane::process_group_alive`]), which also
/// reports a member that really cannot be stopped.
#[cfg(unix)]
fn signal_process_group(pid: u32, signal: nix::sys::signal::Signal) -> Result<()> {
    use nix::errno::Errno;
    use nix::sys::signal::killpg;
    use nix::unistd::Pid;

    match killpg(Pid::from_raw(pid as i32), signal) {
        Ok(()) | Err(Errno::ESRCH) | Err(Errno::EPERM) => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("sending {signal:?} to process group {pid}"))
        }
    }
}

/// The pane's input thread: it owns the blocking stdin writer and performs
/// queued writes in order, one request at a time, so a request's bytes are
/// never interleaved with another's. Ends when the pane is dropped.
fn spawn_input_writer(
    writer: Box<dyn Write + Send>,
    end: InputEnd,
) -> tokio::sync::mpsc::Sender<InputRequest> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<InputRequest>(INPUT_QUEUE);
    thread::spawn(move || {
        let mut writer = Some(writer);
        // Whether the last byte written left a line without its line end.
        let mut line_open = false;
        while let Some(request) = rx.blocking_recv() {
            let progress = request.progress.as_deref();
            let (result, written) = match (&request.data, writer.as_mut()) {
                (_, None) => (Err(std::io::ErrorKind::BrokenPipe.into()), 0),
                (InputData::Bytes(bytes), Some(w)) => {
                    let (result, written) = write_input(w, bytes, progress);
                    if written > 0 {
                        line_open = !matches!(bytes[written - 1], b'\n' | b'\r');
                    }
                    (result, written)
                }
                (InputData::End, Some(w)) => match &end {
                    InputEnd::Close => {
                        writer = None;
                        (Ok(()), 0)
                    }
                    InputEnd::Terminal(fd) => {
                        let eof = terminal_eof(fd.as_ref(), line_open);
                        line_open = false;
                        write_input(w, &eof, progress)
                    }
                },
            };
            if let Some(reply) = request.reply {
                let _ = reply.send(InputOutcome { result, written });
            }
        }
    });
    tx
}

/// A duplicate of the PTY master, so the input thread can read the terminal's
/// settings for as long as it runs. `None` when it cannot be had; the default
/// end-of-file character is used then.
#[cfg(unix)]
fn terminal_fd(master: &dyn MasterPty) -> Option<TerminalFd> {
    use std::os::fd::BorrowedFd;
    let fd = master.as_raw_fd()?;
    // SAFETY: `master` owns `fd` and keeps it open for this call.
    unsafe { BorrowedFd::borrow_raw(fd) }
        .try_clone_to_owned()
        .ok()
}

#[cfg(not(unix))]
fn terminal_fd(_master: &dyn MasterPty) -> Option<TerminalFd> {
    None
}

/// Ctrl-D: the end-of-file character of a terminal in its default settings.
const DEFAULT_VEOF: u8 = 0x04;

/// The bytes that end a terminal's input: its end-of-file character (VEOF),
/// after a newline when a line is open, or nothing when the terminal has
/// end-of-file disabled.
///
/// The newline ends the open line in every mode. A second VEOF would also
/// end it without adding a byte, but only in canonical mode: a line editor
/// in raw mode (readline) takes Ctrl-D on a non-empty line as delete-char and
/// would never end, and the mode can change between this write and the read.
fn terminal_eof(fd: Option<&TerminalFd>, line_open: bool) -> Vec<u8> {
    let Some(veof) = terminal_veof(fd) else {
        return Vec::new();
    };
    if line_open {
        vec![b'\n', veof]
    } else {
        vec![veof]
    }
}

#[cfg(unix)]
fn terminal_veof(fd: Option<&TerminalFd>) -> Option<u8> {
    use nix::sys::termios::{SpecialCharacterIndices, tcgetattr};
    let Some(fd) = fd else {
        return Some(DEFAULT_VEOF);
    };
    let Ok(termios) = tcgetattr(fd) else {
        return Some(DEFAULT_VEOF);
    };
    let veof = termios.control_chars[SpecialCharacterIndices::VEOF as usize];
    // _POSIX_VDISABLE: 0 on Linux, 0xff on macOS and the BSDs.
    (veof != 0 && veof != 0xff).then_some(veof)
}

#[cfg(not(unix))]
fn terminal_veof(_fd: Option<&TerminalFd>) -> Option<u8> {
    Some(DEFAULT_VEOF)
}

/// Write `data`; returns the outcome and how many bytes were written.
fn write_input(
    writer: &mut Box<dyn Write + Send>,
    data: &[u8],
    progress: Option<&AtomicU8>,
) -> (std::io::Result<()>, usize) {
    let cancelled = || std::io::Error::from(std::io::ErrorKind::TimedOut);
    if let Some(progress) = progress
        && progress
            .compare_exchange(
                INPUT_QUEUED,
                INPUT_WRITING,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_err()
    {
        // The waiting writer gave up before the write started.
        return (Err(cancelled()), 0);
    }
    let mut written = 0;
    while written < data.len() {
        if progress.is_some_and(|progress| progress.load(Ordering::SeqCst) == INPUT_CANCELLED) {
            return (Err(cancelled()), written);
        }
        match writer.write(&data[written..]) {
            Ok(0) => return (Err(std::io::ErrorKind::WriteZero.into()), written),
            Ok(n) => written += n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return (Err(error), written),
        }
    }
    (writer.flush(), written)
}

/// Pump one output stream to the hub + log on its own blocking thread. When
/// the last live reader (`remaining` reaching zero) sees EOF, fire
/// `reader_done` so shutdown can wait for the final bytes. With `answer`, the
/// stream is a terminal's and the reader answers the command's status queries
/// through the pane's input queue.
#[allow(clippy::too_many_arguments)]
fn spawn_output_reader(
    mut reader: Box<dyn Read + Send>,
    hub: Arc<OutputHub>,
    screen: Arc<Mutex<vt100::Parser>>,
    activity: Arc<Activity>,
    remaining: Arc<AtomicUsize>,
    reader_done: Arc<tokio::sync::Notify>,
    translate_newlines: bool,
    answer: Option<tokio::sync::mpsc::WeakSender<InputRequest>>,
) {
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let mut queries = crate::termquery::QueryScanner::default();
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    activity.last_ms.store(now_ms(), Ordering::Relaxed);
                    match screen.lock() {
                        Ok(mut p) => {
                            if let Some(input) = &answer {
                                // The cursor position is the one after the
                                // output before the query.
                                queries.feed(&buf[..n], |piece| match piece {
                                    crate::termquery::Piece::Output(bytes) => p.process(bytes),
                                    crate::termquery::Piece::Query(query) => {
                                        let reply = query.reply(p.screen().cursor_position());
                                        answer_query(input, reply);
                                    }
                                });
                            } else if translate_newlines {
                                p.process(&crate::render::onlcr(&buf[..n]));
                            } else {
                                p.process(&buf[..n]);
                            }
                            // Under the screen lock, after processing: see
                            // `Activity`.
                            activity.seq.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(_) => {
                            activity.seq.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    hub.broadcast(&buf[..n]);
                }
                Err(_) => break,
            }
        }
        if remaining.fetch_sub(1, Ordering::SeqCst) == 1 {
            // notify_one arms a permit so a late awaiter still observes it.
            reader_done.notify_waiters();
            reader_done.notify_one();
        }
    });
}

/// Queue the answer to a status query as input, behind input already queued.
/// Never waits: the reader must keep draining output, and a command that does
/// not read its input while the queue is full goes without the answer.
fn answer_query(input: &tokio::sync::mpsc::WeakSender<InputRequest>, reply: Vec<u8>) {
    if let Some(input) = input.upgrade() {
        let _ = input.try_send(InputRequest {
            data: InputData::Bytes(reply),
            reply: None,
            progress: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_log_dir() -> std::path::PathBuf {
        static NEXT_DIR: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "babysit-timestamps-{}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn capture_timestamps_preserve_raw_bytes_and_chunk_offsets() {
        let dir = test_log_dir();
        let path = dir.join("output.log");
        let hub = OutputHub::new();
        hub.configure_log(&path).unwrap();
        let before = now_ms();
        hub.broadcast(b"\x1b[31mhi\r\n");
        hub.broadcast(&[0xff, 0, b'\n']);
        let after = now_ms();
        assert_eq!(std::fs::read(&path).unwrap(), b"\x1b[31mhi\r\n\xff\0\n");
        let metadata = std::fs::read_to_string(dir.join("output.timestamps.jsonl")).unwrap();
        assert!(metadata.ends_with('\n'));
        let rows: Vec<[u64; 3]> = metadata
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(&rows[0][..2], &[0, 9]);
        assert_eq!(&rows[1][..2], &[9, 3]);
        assert!(rows.iter().all(|row| (before..=after).contains(&row[2])));
        drop(hub);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn timestamp_configuration_preserves_append_history_and_resets_empty_log() {
        let dir = test_log_dir();
        let path = dir.join("output.log");
        let metadata = dir.join("output.timestamps.jsonl");
        std::fs::write(&path, b"old").unwrap();
        std::fs::write(&metadata, b"[0,3,1]\n").unwrap();
        let hub = OutputHub::new();
        hub.configure_log(&path).unwrap();
        hub.broadcast(b"new");
        assert_eq!(std::fs::read(&path).unwrap(), b"oldnew");
        assert!(
            std::fs::read_to_string(&metadata)
                .unwrap()
                .starts_with("[0,3,1]\n[3,3,")
        );
        drop(hub);
        std::fs::write(&path, b"").unwrap();
        let hub = OutputHub::new();
        hub.configure_log(&path).unwrap();
        assert_eq!(std::fs::read(&metadata).unwrap(), b"");
        hub.broadcast(b"x");
        assert!(
            std::fs::read_to_string(&metadata)
                .unwrap()
                .starts_with("[0,1,")
        );
        drop(hub);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn timestamp_open_failure_does_not_interrupt_capture_or_delivery() {
        let dir = test_log_dir();
        let path = dir.join("output.log");
        std::fs::create_dir(dir.join("output.timestamps.jsonl")).unwrap();
        let hub = OutputHub::new();
        hub.configure_log(&path).unwrap();
        let mut client = hub.subscribe();
        hub.broadcast(b"still captured");
        assert_eq!(&*chunk(client.recv().await).data, b"still captured");
        assert_eq!(std::fs::read(&path).unwrap(), b"still captured");
        assert!(hub.inner.lock().unwrap().timestamps.is_none());
        assert!(hub.subscribe_resumable(Some(0)).is_ok());
        drop(hub);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn timestamp_write_failure_disables_metadata_only() {
        let dir = test_log_dir();
        let path = dir.join("output.log");
        let hub = OutputHub::new();
        hub.configure_log(&path).unwrap();
        // A read-only file deterministically rejects metadata writes.
        hub.inner.lock().unwrap().timestamps = Some(File::open(&path).unwrap());
        hub.broadcast(b"first");
        assert!(hub.inner.lock().unwrap().timestamps.is_none());
        hub.broadcast(b"second");
        assert_eq!(std::fs::read(&path).unwrap(), b"firstsecond");
        assert!(hub.subscribe_resumable(Some(0)).is_ok());
        drop(hub);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A setup failure (here: the output log cannot be opened) must not leave
    /// the command running unsupervised.
    #[test]
    fn spawn_setup_failure_does_not_leak_the_command() {
        for tty in [false, true] {
            let dir = test_log_dir();
            let log = dir.join("output.log");
            std::fs::create_dir(&log).unwrap();
            let marker = dir.join("started");
            let script = format!("sleep 0.3; touch {}", marker.display());
            let spawned = Pane::spawn(
                &["sh".into(), "-c".into(), script],
                24,
                80,
                &[],
                Some(&log),
                OutputHub::new(),
                tty,
            );
            assert!(spawned.is_err());
            std::thread::sleep(std::time::Duration::from_millis(800));
            assert!(!marker.exists(), "the command kept running (tty={tty})");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn resumable_subscription_uses_persisted_offsets_then_live_chunks() {
        let path = std::env::temp_dir().join(format!(
            "babysit-output-hub-{}-{}.log",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let hub = OutputHub::new();
        hub.configure_log(&path).unwrap();
        hub.broadcast(b"abc");
        let mut resumed = hub.subscribe_resumable(Some(1)).unwrap();
        assert_eq!(resumed.snapshot_end, 3);
        assert!(resumed.backlog.is_none());
        assert_eq!(std::fs::read(&path).unwrap(), b"abc");

        hub.broadcast(b"de");
        let live = chunk(resumed.output.recv().await);
        assert_eq!(live.offset, 3);
        assert_eq!(&*live.data, b"de");

        let fresh = hub.subscribe_resumable(None).unwrap();
        let backlog = fresh.backlog.unwrap();
        assert_eq!(backlog.offset, 0);
        assert_eq!(&*backlog.data, b"abcde");
        assert!(hub.subscribe_resumable(Some(6)).is_err());
        let _ = std::fs::remove_file(path.with_extension("timestamps.jsonl"));
        let _ = std::fs::remove_file(path);
    }

    fn chunk(item: Received) -> OutputChunk {
        match item {
            Received::Chunk(chunk) => chunk,
            Received::Lagged => panic!("unexpected lag"),
        }
    }

    /// A client that stops reading is cut off at the queue bound instead of
    /// growing the worker's memory, and learns that it lagged.
    #[tokio::test]
    async fn a_client_that_does_not_read_lags_at_the_queue_bound() {
        let hub = OutputHub::new();
        let mut slow = hub.subscribe();
        let mut fast = hub.subscribe();
        let block = vec![b'x'; 64 * 1024];
        let mut sent = 0;
        while sent <= CLIENT_QUEUE_CAP {
            hub.broadcast(&block);
            sent += block.len();
            // The fast client keeps up.
            while let Some(item) = fast.try_recv() {
                chunk(item);
            }
        }
        assert!(matches!(slow.recv().await, Received::Lagged));
        assert!(matches!(slow.try_recv(), Some(Received::Lagged)));
        {
            let g = hub.inner.lock().unwrap();
            assert_eq!(g.clients.len(), 1, "the lagged client is no longer fed");
            assert_eq!(g.backlog.len(), BACKLOG_CAP);
        }
        assert_eq!(slow.queue.state.lock().unwrap().bytes, 0);
        hub.broadcast(b"more");
        assert_eq!(&*chunk(fast.recv().await).data, b"more");
        // A dropped client is removed on the next broadcast.
        drop(fast);
        hub.broadcast(b"x");
        assert!(hub.inner.lock().unwrap().clients.is_empty());
    }

    fn break_log(hub: &OutputHub, path: &Path) {
        hub.break_log_for_test(path);
    }

    fn repair_log(hub: &OutputHub, path: &Path) {
        hub.repair_log_for_test(path);
    }

    /// A failed log write is retried from the backlog, so the log stays an
    /// exact copy of the output once writes succeed again.
    #[tokio::test]
    async fn log_write_failure_is_retried_from_the_backlog() {
        let dir = test_log_dir();
        let path = dir.join("output.log");
        let hub = OutputHub::new();
        hub.configure_log(&path).unwrap();
        hub.broadcast(b"one ");
        break_log(&hub, &path);
        hub.broadcast(b"two ");
        assert!(matches!(
            hub.capture_problem(),
            Some(CaptureProblem::Failing { offset: 4, .. })
        ));
        // The change is announced (once) for the note.
        tokio::time::timeout(Duration::from_secs(1), hub.capture_changed())
            .await
            .unwrap();
        hub.broadcast(b"three ");
        // A fresh attach does not need the log; a resume before the end does.
        assert!(hub.subscribe_resumable(None).is_ok());
        assert!(hub.subscribe_resumable(Some(14)).is_ok());
        let error = hub.subscribe_resumable(Some(0)).err().unwrap();
        assert!(error.to_string().contains("unavailable"), "{error:#}");

        repair_log(&hub, &path);
        hub.broadcast(b"four");
        assert_eq!(hub.capture_problem(), None);
        assert_eq!(std::fs::read(&path).unwrap(), b"one two three four");
        assert!(hub.subscribe_resumable(Some(0)).is_ok());

        // A restart configures the log again: offsets must not move.
        hub.configure_log(&path).unwrap();
        hub.broadcast(b"!");
        assert_eq!(hub.subscribe_resumable(None).unwrap().snapshot_end, 19);
        assert_eq!(std::fs::read(&path).unwrap(), b"one two three four!");
        drop(hub);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// When the missing output has left the backlog, capture stops for good
    /// and says where the log ends; it never writes a log with a hole.
    #[test]
    fn log_capture_stops_when_the_backlog_no_longer_covers_the_gap() {
        let dir = test_log_dir();
        let path = dir.join("output.log");
        let hub = OutputHub::new();
        hub.configure_log(&path).unwrap();
        hub.broadcast(b"kept");
        break_log(&hub, &path);
        let block = vec![b'x'; 64 * 1024];
        for _ in 0..(BACKLOG_CAP / block.len() + 1) {
            hub.broadcast(&block);
        }
        repair_log(&hub, &path);
        hub.broadcast(b"late");
        match hub.capture_problem() {
            Some(CaptureProblem::Stopped { offset: 4, error }) => {
                assert!(!error.is_empty())
            }
            other => panic!("unexpected capture state {other:?}"),
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"kept");
        hub.broadcast(b"later");
        assert_eq!(std::fs::read(&path).unwrap(), b"kept");
        assert!(hub.subscribe_resumable(None).is_ok());
        drop(hub);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// At the end of the session a log that is still behind gets one more
    /// attempt; if that fails, the problem is final.
    #[test]
    fn finishing_capture_retries_once_then_reports_where_the_log_ends() {
        let dir = test_log_dir();
        let path = dir.join("output.log");
        let hub = OutputHub::new();
        hub.configure_log(&path).unwrap();
        break_log(&hub, &path);
        hub.broadcast(b"lost");
        assert!(matches!(
            hub.finish_capture(),
            Some(CaptureProblem::Stopped { offset: 0, .. })
        ));

        let hub = OutputHub::new();
        hub.configure_log(&path).unwrap();
        break_log(&hub, &path);
        hub.broadcast(b"saved");
        repair_log(&hub, &path);
        assert_eq!(hub.finish_capture(), None);
        assert_eq!(std::fs::read(&path).unwrap(), b"saved");
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn pipe_pane(script: &str) -> Pane {
        Pane::spawn(
            &["sh".into(), "-c".into(), script.into()],
            24,
            80,
            &[],
            None,
            OutputHub::new(),
            false,
        )
        .unwrap()
    }

    fn kill_pane(pane: &Pane) {
        let _ = pane.force_kill();
    }

    /// Input to a command that does not read it fails after the timeout, on
    /// a single-threaded runtime: the blocking write is not on the runtime.
    #[test]
    fn input_to_a_command_that_does_not_read_times_out_without_blocking() {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let result = runtime.block_on(async {
                let pane = pipe_pane("exec sleep 30");
                let started = std::time::Instant::now();
                let error = pane
                    .send_input(vec![b'x'; 1 << 20], Duration::from_millis(300))
                    .await
                    .unwrap_err();
                // Keystrokes queue behind it without blocking the runtime
                // while there is room.
                pane.queue_input(b"k".to_vec()).await;
                kill_pane(&pane);
                (error, started.elapsed())
            });
            let _ = done_tx.send(result);
        });
        let (error, elapsed) = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("a blocked input write stalled the runtime");
        assert!(error.to_string().contains("timed out"), "{error}");
        // A pipe buffer's worth was written before the write blocked.
        assert!(error.may_have_written());
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    }

    /// A send that times out while it still waits behind another write wrote
    /// nothing, and is never written afterwards.
    #[tokio::test]
    async fn a_send_that_never_started_reports_that_nothing_was_written() {
        let hub = OutputHub::new();
        let mut output = hub.subscribe();
        // Reads one line after a while, then echoes whatever arrives.
        let pane = Pane::spawn(
            &[
                "sh".into(),
                "-c".into(),
                "sleep 1; head -c 70000 >/dev/null; echo drained; exec cat".into(),
            ],
            24,
            80,
            &[],
            None,
            hub,
            false,
        )
        .unwrap();
        let (blocked, queued) = tokio::join!(
            pane.send_input(vec![b'x'; 70000], Duration::from_secs(5)),
            async {
                // Let the first write start and block on the full pipe.
                tokio::time::sleep(Duration::from_millis(100)).await;
                pane.send_input(b"late\n".to_vec(), Duration::from_millis(200))
                    .await
            }
        );
        blocked.unwrap();
        let error = queued.unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
        assert!(!error.may_have_written());
        let mut seen = Vec::new();
        for until in [&b"drained\n"[..], b"next\n"] {
            if until == b"next\n" {
                // Only once `head` is gone, so it cannot take this input.
                pane.send_input(b"next\n".to_vec(), Duration::from_secs(2))
                    .await
                    .unwrap();
            }
            while !seen.ends_with(until) {
                let item = tokio::time::timeout(Duration::from_secs(5), output.recv())
                    .await
                    .unwrap();
                seen.extend_from_slice(&chunk(item).data);
            }
        }
        kill_pane(&pane);
        assert_eq!(seen, b"drained\nnext\n", "the cancelled send was written");
    }

    /// A command that closed its stdin makes `send_input` fail (EPIPE) instead
    /// of reporting the text as sent.
    #[tokio::test]
    async fn input_to_a_closed_stdin_reports_the_error() {
        let pane = pipe_pane("exec 0<&-; exec sleep 30");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let error = loop {
            match pane
                .send_input(b"hello\n".to_vec(), Duration::from_secs(2))
                .await
            {
                Err(error) => break error,
                // The shell may not have closed stdin yet.
                Ok(()) => {
                    assert!(std::time::Instant::now() < deadline, "input never failed");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        };
        kill_pane(&pane);
        assert!(
            format!("{error:#}").to_lowercase().contains("broken pipe"),
            "{error:#}"
        );
        assert!(!error.may_have_written(), "no byte was taken");
    }

    /// `send_input` writes its bytes as one unit and they arrive in order.
    #[tokio::test]
    async fn input_is_delivered_in_order() {
        let hub = OutputHub::new();
        let mut output = hub.subscribe();
        let pane = Pane::spawn(&["cat".into()], 24, 80, &[], None, hub, false).unwrap();
        pane.queue_input(b"a".to_vec()).await;
        pane.send_input(b"b\n".to_vec(), Duration::from_secs(2))
            .await
            .unwrap();
        let mut seen = Vec::new();
        while !seen.ends_with(b"\n") {
            let item = tokio::time::timeout(Duration::from_secs(5), output.recv())
                .await
                .unwrap();
            seen.extend_from_slice(&chunk(item).data);
        }
        assert_eq!(seen, b"ab\n");
        kill_pane(&pane);
    }

    /// Read `pane`'s output until the command exits; returns it and the exit.
    async fn output_until_exit(pane: &Pane, output: &mut OutputReceiver) -> (Vec<u8>, ExitInfo) {
        let exited = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(info) = pane.exit_info() {
                    return info;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        let Ok(info) = exited else {
            kill_pane(pane);
            panic!("the command did not see the end of its input");
        };
        tokio::time::timeout(Duration::from_secs(5), pane.reader_done.notified())
            .await
            .ok();
        let mut seen = Vec::new();
        while let Ok(item) = tokio::time::timeout(Duration::from_millis(200), output.recv()).await {
            seen.extend_from_slice(&chunk(item).data);
        }
        (seen, info)
    }

    /// Ending a pipe session's input closes the command's stdin after the
    /// input queued before it, and later input fails.
    #[tokio::test]
    async fn end_input_closes_a_pipe() {
        let hub = OutputHub::new();
        let mut output = hub.subscribe();
        let pane = Pane::spawn(
            &["sh".into(), "-c".into(), "wc -c; sleep 30".into()],
            24,
            80,
            &[],
            None,
            hub,
            false,
        )
        .unwrap();
        pane.queue_input(b"abc".to_vec()).await;
        pane.end_input().await;
        let error = pane
            .send_input(b"late\n".to_vec(), Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(!error.may_have_written());
        let mut seen = Vec::new();
        while !seen.ends_with(b"\n") {
            let item = tokio::time::timeout(Duration::from_secs(5), output.recv())
                .await
                .expect("wc did not see EOF");
            seen.extend_from_slice(&chunk(item).data);
        }
        assert_eq!(String::from_utf8_lossy(&seen).trim(), "3");
        kill_pane(&pane);
    }

    /// A PTY session gets the terminal's end-of-file character, after a
    /// newline that ends an open line.
    #[tokio::test]
    async fn end_input_types_end_of_file_into_a_pty() {
        for (input, count) in [(&b"abc\n"[..], "4"), (b"abc", "4"), (b"", "0")] {
            let hub = OutputHub::new();
            let mut output = hub.subscribe();
            let pane = Pane::spawn(
                &[
                    "sh".into(),
                    "-c".into(),
                    // No echo: only the count is printed.
                    "stty -echo; echo ready; n=$(wc -c); echo \"count:$((n))\"".into(),
                ],
                24,
                80,
                &[],
                None,
                hub,
                true,
            )
            .unwrap();
            let mut seen = Vec::new();
            while !String::from_utf8_lossy(&seen).contains("ready") {
                let item = tokio::time::timeout(Duration::from_secs(5), output.recv())
                    .await
                    .unwrap();
                seen.extend_from_slice(&chunk(item).data);
            }
            pane.queue_input(input.to_vec()).await;
            pane.end_input().await;
            let (rest, info) = output_until_exit(&pane, &mut output).await;
            seen.extend_from_slice(&rest);
            let text = String::from_utf8_lossy(&seen);
            assert!(
                text.contains(&format!("count:{count}")),
                "{input:?}: {text:?}"
            );
            assert_eq!(info.code, Some(0));
        }
    }

    /// A line editor in raw mode (bash's readline) reads Ctrl-D on an empty
    /// line as the end of input: `bash -s` with a script typed into its
    /// terminal runs it and exits. macOS only: Linux turns an end-of-file
    /// queued in canonical mode into NUL when readline switches to raw mode,
    /// which is why a foreground run with piped stdin uses pipes.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn end_input_ends_an_interactive_bash() {
        if std::process::Command::new("bash")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let hub = OutputHub::new();
        let mut output = hub.subscribe();
        let pane = Pane::spawn(
            &[
                "bash".into(),
                "--norc".into(),
                "--noprofile".into(),
                "-s".into(),
            ],
            24,
            80,
            &[("PS1".into(), "$ ".into())],
            None,
            hub,
            true,
        )
        .unwrap();
        // The last line has no newline: it runs too.
        pane.queue_input(b"echo one-$((1+1))\necho two-$((2+1))".to_vec())
            .await;
        pane.end_input().await;
        let (seen, info) = output_until_exit(&pane, &mut output).await;
        let text = String::from_utf8_lossy(&seen);
        assert!(text.contains("one-2") && text.contains("two-3"), "{text:?}");
        assert_eq!(info.code, Some(0), "{text:?}");
    }

    /// Pipe output renders lines at column 0 in the live screen, and the
    /// screenshot's `screen_seq` counts the chunks it shows.
    #[test]
    fn pipe_output_screenshot_has_no_staircase() {
        let pane = pipe_pane("printf 'a\\nb\\nc\\n'");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let shot = pane.screenshot(ShotFormat::Plain, true);
            if shot["text"] == "a\nb\nc" {
                assert!(shot["screen_seq"].as_u64().unwrap() >= 1);
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "screen: {:?}",
                shot["text"]
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// macOS reports EPERM for a process group whose members are all zombies.
    /// That is not a failed signal: the group is gone once they are reaped.
    #[cfg(unix)]
    #[test]
    fn a_group_of_zombies_is_not_a_signalling_error() {
        use nix::sys::signal::Signal;
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("true")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        // Let it exit, unreaped: the group now holds only a zombie.
        let zombie_deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let state = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            if String::from_utf8_lossy(&state.stdout).contains('Z') {
                break;
            }
            assert!(std::time::Instant::now() < zombie_deadline);
            thread::sleep(Duration::from_millis(10));
        }
        signal_process_group(pid, Signal::SIGHUP).unwrap();
        signal_process_group(pid, Signal::SIGKILL).unwrap();
        child.wait().unwrap();
        signal_process_group(pid, Signal::SIGKILL).unwrap();
    }
}
