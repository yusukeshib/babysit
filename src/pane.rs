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
use std::path::{Path, PathBuf};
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

/// Maximum bytes of output kept in memory while the log writer is behind (a
/// full or stalled disk). Past it the oldest unwritten output is dropped: the
/// log gets a hole there (offsets stay exact), listed in `output.gaps.jsonl`.
pub(crate) const PENDING_CAP: usize = 64 << 20; // 64 MiB

/// Output the writer takes per write, so unwritten output is written (and
/// can be dropped while the writer is blocked) in bounded steps.
const WRITE_BATCH: usize = 1 << 20;

/// How long the writer waits before it retries a failed write.
const RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Fans PTY output out to attached clients, keeps a bounded backlog so a
/// newly attached client can be caught up, and queues the output for the log
/// writer. The backlog, the write queue and the client list share one lock,
/// so `subscribe` snapshots the backlog and registers atomically — a client
/// sees the backlog then live output with no gap and no duplicate.
///
/// Only the writer thread (started by [`configure_log`](Self::configure_log))
/// writes the log, never under that lock, so neither the output readers nor
/// the async runtime ever wait for the disk. When writes fail (a full disk)
/// the writer keeps up to [`PENDING_CAP`] of output in memory and retries
/// every [`RETRY_INTERVAL`], whether or not more output arrives; output that
/// no longer fits is dropped and leaves a hole in the log, so the log is
/// written again once the disk has room.
#[derive(Default)]
pub struct OutputHub {
    /// Lock order: `capture` before `inner`.
    inner: Mutex<HubInner>,
    /// The capture files, written only by the writer thread (tests replace
    /// them).
    capture: Mutex<CaptureFiles>,
    wake: Arc<Wake>,
    /// Signalled when the state of output capture changes (writes started
    /// failing, recovered, or output was lost), so the worker can record it.
    capture_changed: tokio::sync::Notify,
}

impl Drop for OutputHub {
    fn drop(&mut self) {
        // The writer exits without writing more.
        self.wake.update(|state| state.closed = true);
    }
}

/// The files output is captured to. `log` is `None` before capture is
/// configured.
#[derive(Default)]
struct CaptureFiles {
    log: Option<File>,
    timestamps: Option<File>,
    /// Where lost ranges are recorded (`output.gaps.jsonl`).
    gaps_path: Option<PathBuf>,
    /// Opened when the first range is recorded.
    gaps: Option<File>,
    /// A row write failed part way: the next row starts on a new line.
    gaps_torn: bool,
    /// Writes past this offset fail as if the disk were full: a log in the
    /// memory-backed spill directory must not grow without bound.
    limit: Option<u64>,
}

/// The error of a write past [`CaptureFiles::limit`].
fn limit_reached(limit: u64) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::StorageFull,
        format!(
            "the session's log in memory is full ({} MiB) until the disk has room",
            limit >> 20
        ),
    )
}

impl CaptureFiles {
    /// Record `[from, to)` as lost and extend the log over it with a hole, so
    /// the bytes after it keep their offsets. The row comes first: a hole
    /// nobody can tell from output is worse than a row for a hole the next
    /// attempt makes.
    fn make_hole(&mut self, from: u64, to: u64) -> std::io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let Some(log) = self.log.as_ref() else {
            return Ok(());
        };
        if self.gaps.is_none()
            && let Some(path) = &self.gaps_path
        {
            self.gaps = Some(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .mode(crate::session::PRIVATE_FILE_MODE)
                    .open(path)?,
            );
        }
        if let Some(gaps) = self.gaps.as_mut() {
            let row = format!("{}[{from},{to}]\n", if self.gaps_torn { "\n" } else { "" });
            self.gaps_torn = true;
            gaps.write_all(row.as_bytes())?;
            self.gaps_torn = false;
        }
        log.set_len(to)
    }
}

/// Wakes the writer thread.
#[derive(Default)]
struct Wake {
    state: Mutex<WakeState>,
    cv: std::sync::Condvar,
}

#[derive(Default)]
struct WakeState {
    /// Output was queued since the writer last looked.
    work: bool,
    /// The session is ending: write what is queued once more, then stop.
    finish: bool,
    /// The hub is gone: stop at once.
    closed: bool,
    /// The writer has stopped.
    done: bool,
    /// [`RETRY_INTERVAL`] unless a test changes it.
    retry: Option<Duration>,
    /// Retry at once (tests, a moved log).
    poke: bool,
}

impl Wake {
    fn update(&self, change: impl FnOnce(&mut WakeState)) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        change(&mut state);
        self.cv.notify_all();
    }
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
    /// The end of the range to replay from the log (the resume offset when
    /// there is nothing to replay). The log holds every byte before it.
    pub snapshot_end: u64,
    /// Output to send before the queue, in order, starting at
    /// `snapshot_end` (or at the resume offset): a fresh client's backlog, or
    /// for a resume the output not yet in the log when the client subscribed
    /// (the queued chunks themselves, so a long one is never copied).
    pub backlog: VecDeque<OutputChunk>,
}

#[cfg(test)]
impl ResumeSubscription {
    /// The backlog as one chunk.
    pub(crate) fn backlog_joined(&self) -> Option<OutputChunk> {
        let first = self.backlog.front()?;
        let data: Vec<u8> = self
            .backlog
            .iter()
            .flat_map(|c| c.data.iter().copied())
            .collect();
        Some(OutputChunk {
            offset: first.offset,
            data: data.into(),
        })
    }
}

/// What is wrong with output capture: writes failing now, output lost so
/// far, or both.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CaptureProblem {
    /// Writing the log fails at this offset; the writer retries.
    pub failing: Option<Failing>,
    /// Output that never reached the log.
    pub lost: Option<Loss>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failing {
    pub offset: u64,
    pub error: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Loss {
    /// Lost bytes in all.
    pub bytes: u64,
    /// Lost ranges, each a hole in the log listed in `output.gaps.jsonl`.
    pub ranges: u64,
    /// Set when the session ended before the last unwritten output could be
    /// written: the log ends at this offset.
    pub ends_at: Option<u64>,
    /// The write error when the output was lost.
    pub error: String,
}

impl std::fmt::Display for CaptureProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut parts = Vec::new();
        if let Some(Failing { offset, error }) = &self.failing {
            parts.push(format!(
                "writing the output log failed at byte {offset} ({error}); babysit keeps up to \
                 {} MiB of output in memory and retries every {}s",
                PENDING_CAP >> 20,
                RETRY_INTERVAL.as_secs()
            ));
        }
        if let Some(Loss {
            bytes,
            ranges,
            ends_at,
            error,
        }) = &self.lost
        {
            let mut lost = format!("{bytes} bytes of output were lost ({error})");
            if *ranges > 0 {
                lost.push_str(&format!(
                    "; {ranges} lost range(s) are holes in the output log, listed in output.gaps.jsonl"
                ));
            }
            if let Some(end) = ends_at {
                lost.push_str(&format!(
                    "; the output log ends at byte {end}, later output is missing"
                ));
            }
            parts.push(lost);
        }
        f.write_str(&parts.join("; "))
    }
}

/// What [`OutputHub::read_memory`] found at the offset asked for.
#[derive(Debug, PartialEq, Eq)]
pub enum MemoryRead {
    /// The output from there (empty at the end).
    Data(Vec<u8>),
    /// The output from there up to `end` was lost: it will be a hole in the
    /// log.
    Lost { end: u64 },
    /// The log has it (or will have it, once capture ended): read the log.
    OnDisk,
}

/// Output queued for the log writer, in offset order.
#[derive(Clone)]
enum Pending {
    Data {
        chunk: OutputChunk,
        timestamp: u64,
    },
    /// Output dropped before it was written: the writer records the range
    /// and leaves a hole for it.
    Lost {
        offset: u64,
        len: u64,
    },
}

impl Pending {
    fn end(&self) -> u64 {
        match self {
            Self::Data { chunk, .. } => chunk.end(),
            Self::Lost { offset, len } => offset + len,
        }
    }

    /// Bytes held in memory.
    fn bytes(&self) -> usize {
        match self {
            Self::Data { chunk, .. } => chunk.data.len(),
            Self::Lost { .. } => 0,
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
    /// The writer runs: output is queued in `pending`.
    capturing: bool,
    /// Offset up to which the log holds the output (lost ranges as holes).
    log_end: u64,
    /// While capturing: everything in `[log_end, next_offset)`, in order.
    pending: VecDeque<Pending>,
    /// Bytes held by `pending`.
    pending_bytes: usize,
    /// Leading `pending` entries the writer is writing now. They are never
    /// dropped: the write may still succeed.
    in_flight: usize,
    /// [`PENDING_CAP`] unless a test changes it.
    pending_cap: Option<usize>,
    failing: Option<Failing>,
    lost: Option<Loss>,
    clients: Vec<Arc<ClientQueue>>,
}

impl HubInner {
    /// Drop the oldest unwritten output past [`PENDING_CAP`], except what the
    /// writer is writing and the newest chunk, turning it into lost ranges.
    /// Returns whether a new lost range began.
    fn shed(&mut self) -> bool {
        let mut began = false;
        while self.pending_bytes > self.pending_cap.unwrap_or(PENDING_CAP) {
            let last = self.pending.len().saturating_sub(1);
            let Some(j) =
                (self.in_flight..last).find(|&j| matches!(self.pending[j], Pending::Data { .. }))
            else {
                break;
            };
            let Pending::Data { chunk, .. } = &self.pending[j] else {
                unreachable!("found a data entry");
            };
            // Only the front entry can be partly written.
            let start = chunk.offset.max(self.log_end);
            let end = chunk.end();
            self.pending_bytes -= chunk.data.len();
            let error = self
                .failing
                .as_ref()
                .map_or_else(|| "the log writer fell behind".into(), |f| f.error.clone());
            let loss = self.lost.get_or_insert_with(|| Loss {
                bytes: 0,
                ranges: 0,
                ends_at: None,
                error: String::new(),
            });
            loss.bytes += end - start;
            loss.error = error;
            match (j > self.in_flight).then(|| &mut self.pending[j - 1]) {
                Some(Pending::Lost { offset, len }) if *offset + *len == start => {
                    *len += end - start;
                    self.pending.remove(j);
                }
                _ => {
                    loss.ranges += 1;
                    began = true;
                    self.pending[j] = Pending::Lost {
                        offset: start,
                        len: end - start,
                    };
                }
            }
        }
        began
    }

    /// Record a write attempt that got the log to `end`, with `result`.
    /// Returns whether the capture state changed.
    fn written(&mut self, end: u64, result: &std::io::Result<()>) -> bool {
        self.in_flight = 0;
        self.log_end = end;
        while self.pending.front().is_some_and(|p| p.end() <= end) {
            if let Some(done) = self.pending.pop_front() {
                self.pending_bytes -= done.bytes();
            }
        }
        match result {
            Ok(()) => self.failing.take().is_some(),
            Err(error) => {
                let first = self.failing.is_none();
                self.failing = Some(Failing {
                    offset: end,
                    error: error.to_string(),
                });
                first
            }
        }
    }

    /// Output from `from` to the end, from memory (empty when there is
    /// none). Fails when part of it was lost or is not held in memory.
    fn pending_from(&self, from: u64) -> Result<VecDeque<OutputChunk>> {
        let mut chunks = VecDeque::new();
        if from >= self.next_offset {
            return Ok(chunks);
        }
        if !self.capturing || from < self.log_end {
            anyhow::bail!("output from byte {from} is not in the output log");
        }
        for entry in &self.pending {
            if entry.end() <= from {
                continue;
            }
            match entry {
                Pending::Lost { offset, len } => anyhow::bail!(
                    "output from byte {offset} to {} was lost: it could not be written to the \
                     output log",
                    offset + len
                ),
                Pending::Data { chunk, .. } if chunk.offset < from => {
                    let skip = (from - chunk.offset) as usize;
                    chunks.push_back(OutputChunk {
                        offset: from,
                        data: Arc::from(&chunk.data[skip..]),
                    });
                }
                Pending::Data { chunk, .. } => chunks.push_back(chunk.clone()),
            }
        }
        Ok(chunks)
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

    /// Configure the append-only log once and start its writer. All output
    /// readers write through the hub so pipe-mode stdout/stderr have one
    /// total order and offsets map exactly to bytes in the persisted log.
    /// Later calls (restarts) keep the existing capture and its offsets.
    pub fn configure_log(self: &Arc<Self>, path: &Path) -> std::io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let poisoned = || std::io::Error::other("output hub poisoned");
        // A restart finds the log configured without waiting for the
        // writer, which may still be writing.
        if self.inner.lock().map_err(|_| poisoned())?.log_configured {
            return Ok(());
        }
        // Private: output routinely contains secrets (the mode only applies
        // when the file is created).
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(crate::session::PRIVATE_FILE_MODE)
            .open(path)?;
        let len = file.metadata()?.len();
        // An empty raw log starts a new capture; otherwise preserve the
        // append-only metadata history. Missing coverage is valid.
        let timestamps = OpenOptions::new()
            .create(true)
            .write(true)
            .append(len != 0)
            .truncate(len == 0)
            .mode(crate::session::PRIVATE_FILE_MODE)
            .open(path.with_extension("timestamps.jsonl"))
            .ok();
        let mut files = self.capture.lock().map_err(|_| poisoned())?;
        let mut g = self.inner.lock().map_err(|_| poisoned())?;
        if g.log_configured {
            return Ok(());
        }
        let hub = Arc::downgrade(self);
        let wake = self.wake.clone();
        spawn_thread("babysit-log", move || write_log(hub, wake))?;
        g.next_offset = len;
        g.backlog_start = len;
        g.log_end = len;
        g.log_configured = true;
        g.capturing = true;
        files.log = Some(file);
        files.timestamps = timestamps;
        files.gaps_path = Some(crate::rawlog::gaps_path(path));
        Ok(())
    }

    /// Append a chunk to the backlog, push it to every attached client and
    /// queue it for the log writer. Never waits for the disk.
    pub fn broadcast(&self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        // When the chunk arrived, not when the disk let it be written.
        let timestamp = now_ms();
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
        let chunk = OutputChunk {
            offset,
            data: Arc::from(data),
        };
        if !g.clients.is_empty() {
            g.clients.retain(|client| client.push(&chunk));
        }
        if !g.capturing {
            return;
        }
        g.pending_bytes += chunk.data.len();
        g.pending.push_back(Pending::Data { chunk, timestamp });
        let lost = g.shed();
        drop(g);
        if lost {
            self.capture_changed.notify_one();
        }
        self.wake.update(|state| state.work = true);
    }

    /// Write the queued output until none is left (true) or a write fails
    /// (false). Runs on the writer thread.
    fn write_pending(&self) -> bool {
        let Ok(mut files) = self.capture.lock() else {
            return false;
        };
        loop {
            let (batch, start) = {
                let Ok(mut g) = self.inner.lock() else {
                    return false;
                };
                if g.pending.is_empty() {
                    return true;
                }
                let mut taken = 0;
                let mut bytes = 0;
                for entry in &g.pending {
                    taken += 1;
                    bytes += entry.bytes();
                    if bytes >= WRITE_BATCH {
                        break;
                    }
                }
                g.in_flight = taken;
                let batch: Vec<Pending> = g.pending.iter().take(taken).cloned().collect();
                (batch, g.log_end)
            };
            let mut end = start;
            let mut rows = Vec::new();
            let mut result = Ok(());
            for entry in &batch {
                result = match entry {
                    Pending::Lost { offset, len } => {
                        let to = offset + len;
                        files.make_hole(end, to).map(|()| end = to)
                    }
                    Pending::Data { chunk, timestamp } => {
                        // The front chunk may be partly written already.
                        let skip = end.saturating_sub(chunk.offset) as usize;
                        let limit = files.limit;
                        match files.log.as_mut() {
                            Some(log) => {
                                let data = &chunk.data[skip..];
                                let written = match limit {
                                    Some(limit) if end + data.len() as u64 > limit => {
                                        let room = limit.saturating_sub(end) as usize;
                                        write_tracking(log, &data[..room], &mut end)
                                            .and(Err(limit_reached(limit)))
                                    }
                                    _ => write_tracking(log, data, &mut end),
                                };
                                if written.is_ok() && skip == 0 {
                                    rows.push(format!(
                                        "[{},{},{timestamp}]\n",
                                        chunk.offset,
                                        chunk.data.len()
                                    ));
                                }
                                written
                            }
                            // Capture switched off (tests): nothing to write.
                            None => {
                                end = chunk.end();
                                Ok(())
                            }
                        }
                    }
                };
                if result.is_err() {
                    break;
                }
            }
            if result.is_err() {
                // Rows for a log with a missing range would be wrong.
                files.timestamps = None;
            } else if let Some(timestamps) = files.timestamps.as_mut()
                && timestamps.write_all(rows.concat().as_bytes()).is_err()
            {
                // Metadata is optional: never interrupt raw capture.
                files.timestamps = None;
            }
            let changed = match self.inner.lock() {
                Ok(mut g) => g.written(end, &result),
                Err(_) => return false,
            };
            if changed {
                self.capture_changed.notify_one();
            }
            if result.is_err() {
                return false;
            }
        }
    }

    /// The writer stops: output still queued is lost, and the log ends where
    /// it got to.
    fn stop_writing(&self) {
        let Ok(mut g) = self.inner.lock() else {
            return;
        };
        g.capturing = false;
        let unwritten: u64 = g
            .pending
            .iter()
            .map(|entry| match entry {
                // Counted when it was dropped.
                Pending::Lost { .. } => 0,
                Pending::Data { chunk, .. } => chunk.end() - chunk.offset.max(g.log_end),
            })
            .sum();
        let has_lost_range = g
            .pending
            .iter()
            .any(|entry| matches!(entry, Pending::Lost { .. }));
        g.pending.clear();
        g.pending_bytes = 0;
        g.in_flight = 0;
        let error = g.failing.take().map(|f| f.error);
        if unwritten == 0 && !has_lost_range {
            return;
        }
        let ends_at = g.log_end;
        let loss = g.lost.get_or_insert_with(|| Loss {
            bytes: 0,
            ranges: 0,
            ends_at: None,
            error: String::new(),
        });
        loss.bytes += unwritten;
        loss.ends_at = Some(ends_at);
        if let Some(error) = error {
            loss.error = error;
        }
        drop(g);
        self.capture_changed.notify_one();
    }

    /// Limit the log to `limit` bytes (see [`CaptureFiles::limit`]).
    pub fn set_log_limit(&self, limit: Option<u64>) {
        if let Ok(mut files) = self.capture.lock() {
            files.limit = limit;
        }
    }

    /// Move the log: with the writer paused, `relocate` copies the log
    /// files and returns the log's new path; the writer then continues there,
    /// without a limit. Output keeps arriving in memory meanwhile. If
    /// `relocate` fails, nothing changes.
    pub fn move_log(
        &self,
        relocate: impl FnOnce() -> std::io::Result<PathBuf>,
    ) -> std::io::Result<()> {
        let mut files = self
            .capture
            .lock()
            .map_err(|_| std::io::Error::other("output hub poisoned"))?;
        let path = relocate()?;
        if files.log.is_some() {
            files.log = Some(OpenOptions::new().append(true).open(&path)?);
        }
        if files.timestamps.is_some() {
            files.timestamps = OpenOptions::new()
                .append(true)
                .open(path.with_extension("timestamps.jsonl"))
                .ok();
        }
        files.gaps = None;
        files.gaps_path = Some(crate::rawlog::gaps_path(&path));
        files.limit = None;
        drop(files);
        // Writes that failed at the limit go on now.
        self.wake.update(|state| state.poke = true);
        Ok(())
    }

    /// Make the log reject writes (a read-only handle), as a full disk would.
    #[cfg(test)]
    pub(crate) fn break_log_for_test(&self, path: &Path) {
        self.capture.lock().unwrap().log = Some(File::open(path).unwrap());
    }

    /// Make the log write to `log` instead (`None`: capture nothing).
    #[cfg(test)]
    pub(crate) fn replace_log_for_test(&self, log: Option<File>) {
        self.capture.lock().unwrap().log = log;
    }

    /// Undo [`break_log_for_test`](Self::break_log_for_test).
    #[cfg(test)]
    pub(crate) fn repair_log_for_test(&self, path: &Path) {
        self.capture.lock().unwrap().log =
            Some(OpenOptions::new().append(true).open(path).unwrap());
    }

    /// Retry failed writes after `retry` instead of [`RETRY_INTERVAL`].
    #[cfg(test)]
    pub(crate) fn set_retry_for_test(&self, retry: Duration) {
        self.wake.update(|state| state.retry = Some(retry));
    }

    /// Retry a failed write now.
    #[cfg(test)]
    pub(crate) fn poke_for_test(&self) {
        self.wake.update(|state| state.poke = true);
    }

    /// Keep at most `cap` bytes of unwritten output.
    #[cfg(test)]
    pub(crate) fn set_pending_cap_for_test(&self, cap: usize) {
        self.inner.lock().unwrap().pending_cap = Some(cap);
    }

    /// Wait until the writer has written everything queued or a write
    /// failed.
    #[cfg(test)]
    pub(crate) fn settle_for_test(&self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            {
                let g = self.inner.lock().unwrap();
                if g.failing.is_some() || (g.pending.is_empty() && g.in_flight == 0) {
                    return;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the writer did not settle"
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// End capture: the writer tries once more to write what is queued; what
    /// it cannot write is lost. Returns the remaining problem, if any. Waits
    /// off the runtime.
    pub async fn finish_capture(self: &Arc<Self>) -> Option<CaptureProblem> {
        let hub = self.clone();
        let _ = tokio::task::spawn_blocking(move || hub.finish_capture_blocking()).await;
        self.capture_problem()
    }

    fn finish_capture_blocking(&self) -> Option<CaptureProblem> {
        let capturing = self.inner.lock().ok()?.capturing;
        if capturing {
            let mut state = self.wake.state.lock().unwrap_or_else(|e| e.into_inner());
            state.finish = true;
            self.wake.cv.notify_all();
            while !state.done {
                state = self.wake.cv.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        }
        self.capture_problem()
    }

    /// The current problem with output capture, if any.
    pub fn capture_problem(&self) -> Option<CaptureProblem> {
        let g = self.inner.lock().ok()?;
        (g.failing.is_some() || g.lost.is_some()).then(|| CaptureProblem {
            failing: g.failing.clone(),
            lost: g.lost.clone(),
        })
    }

    /// The offset just past the output so far: where the log will end once
    /// the writer catches up (the log may be shorter).
    pub fn output_end(&self) -> u64 {
        self.inner.lock().map_or(0, |g| g.next_offset)
    }

    /// Output from `since`, at most `max` bytes, for a reader that has read
    /// the log to its end while the writer is behind (a full or stalled
    /// disk). Also returns the output end.
    pub fn read_memory(&self, since: u64, max: usize) -> (MemoryRead, u64) {
        let Ok(g) = self.inner.lock() else {
            return (MemoryRead::OnDisk, 0);
        };
        let end = g.next_offset;
        if since >= end {
            return (MemoryRead::Data(Vec::new()), end);
        }
        if !g.capturing || since < g.log_end {
            return (MemoryRead::OnDisk, end);
        }
        let mut data = Vec::new();
        for entry in &g.pending {
            if entry.end() <= since {
                continue;
            }
            if data.len() >= max {
                break;
            }
            match entry {
                Pending::Lost { offset, len } => {
                    if data.is_empty() {
                        return (MemoryRead::Lost { end: offset + len }, end);
                    }
                    break;
                }
                Pending::Data { chunk, .. } => {
                    let from = since.max(chunk.offset) - chunk.offset;
                    let bytes = &chunk.data[from as usize..];
                    let take = bytes.len().min(max - data.len());
                    data.extend_from_slice(&bytes[..take]);
                }
            }
        }
        (MemoryRead::Data(data), end)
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

    /// The backlog from `from` on (at or after `backlog_start`), if any.
    fn backlog_chunk(g: &HubInner, from: u64) -> Option<OutputChunk> {
        let skip = usize::try_from(from.checked_sub(g.backlog_start)?).ok()?;
        (skip < g.backlog.len()).then(|| OutputChunk {
            offset: from,
            data: g.backlog.range(skip..).copied().collect::<Vec<u8>>().into(),
        })
    }

    /// Register a client that receives the bounded backlog (queued first),
    /// then live output.
    pub fn subscribe(&self) -> OutputReceiver {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let backlog = Self::backlog_chunk(&g, g.backlog_start);
        Self::register(&mut g, backlog)
    }

    /// Atomically capture the current end and subscribe to subsequent chunks.
    /// A fresh client also receives the bounded backlog with its true offset.
    /// A resumed client replays the range up to `snapshot_end` from
    /// output.log, then gets `backlog` (output not yet written to the log,
    /// from memory), then the queued live chunks. This works while log
    /// writes fail; a resume into output that was lost fails.
    pub fn subscribe_resumable(&self, since: Option<u64>) -> Result<ResumeSubscription> {
        let mut g = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("output hub poisoned"))?;
        let end = g.next_offset;
        let (snapshot_end, backlog) = match since {
            None => (
                end,
                Self::backlog_chunk(&g, g.backlog_start)
                    .into_iter()
                    .collect(),
            ),
            Some(since) if since > end => anyhow::bail!("resume offset is beyond output end"),
            Some(since) if since == end => (end, VecDeque::new()),
            Some(since) => {
                if !g.log_configured {
                    anyhow::bail!("output log is unavailable for resume");
                }
                // The log holds everything before `log_end`; the rest is in
                // memory.
                let from = since.max(g.log_end);
                let backlog = g
                    .pending_from(from)
                    .context("output log is unavailable for resume")?;
                (from, backlog)
            }
        };
        let output = Self::register(&mut g, None);
        Ok(ResumeSubscription {
            output,
            snapshot_end,
            backlog,
        })
    }
}

/// The writer thread: writes queued output whenever there is some, and
/// after a failure retries every [`RETRY_INTERVAL`] (more output does not
/// make it retry sooner). It holds the hub only while writing, so dropping
/// the hub ends it.
fn write_log(hub: std::sync::Weak<OutputHub>, wake: Arc<Wake>) {
    let mut retry_at: Option<std::time::Instant> = None;
    loop {
        let finishing = {
            let mut state = wake.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if state.closed {
                    state.done = true;
                    wake.cv.notify_all();
                    return;
                }
                if state.finish {
                    break true;
                }
                if state.poke {
                    state.poke = false;
                    state.work = false;
                    break false;
                }
                match retry_at {
                    None if state.work => {
                        state.work = false;
                        break false;
                    }
                    None => {
                        state = wake.cv.wait(state).unwrap_or_else(|e| e.into_inner());
                    }
                    Some(at) => {
                        let now = std::time::Instant::now();
                        if now >= at {
                            state.work = false;
                            break false;
                        }
                        state = wake
                            .cv
                            .wait_timeout(state, at - now)
                            .unwrap_or_else(|e| e.into_inner())
                            .0;
                    }
                }
            }
        };
        let Some(hub) = hub.upgrade() else {
            wake.update(|state| state.done = true);
            return;
        };
        if finishing {
            // Queue nothing more; what is queued gets this one attempt.
            if let Ok(mut g) = hub.inner.lock() {
                g.capturing = false;
            }
            if !hub.write_pending() {
                hub.stop_writing();
            }
            drop(hub);
            wake.update(|state| state.done = true);
            return;
        }
        let written = hub.write_pending();
        drop(hub);
        retry_at = (!written).then(|| {
            let retry = wake.state.lock().map_or(RETRY_INTERVAL, |state| {
                state.retry.unwrap_or(RETRY_INTERVAL)
            });
            std::time::Instant::now() + retry
        });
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
    /// [`INPUT_WROTE`], [`INPUT_CANCELLED`]), shared with the waiting writer
    /// so it can tell whether any byte may have been written when it gives
    /// up.
    progress: Option<Arc<AtomicU8>>,
    /// When the waiting writer gives up: no piece is started after it.
    deadline: Option<std::time::Instant>,
}

impl InputRequest {
    /// A request nobody waits for.
    fn unwaited(data: InputData) -> Self {
        Self {
            data,
            reply: None,
            progress: None,
            deadline: None,
        }
    }
}

/// What an [`InputRequest`] asks the input thread to do.
enum InputData {
    /// Write these bytes, typed or sent by a client.
    Bytes(Vec<u8>),
    /// Write the worker's answer to a terminal status query. It is not part
    /// of the client's input, so it does not open or close a line (see
    /// [`terminal_eof`]).
    Answer(Vec<u8>),
    /// End the command's input (see [`Pane::end_input`]).
    End,
}

/// The most bytes handed to the command's input in one `write(2)`. Before
/// each write the input thread waits until the input has room
/// ([`wait_writable`]), so a write rarely blocks and a waited-for write stops
/// at its deadline. 512 is `PIPE_BUF` on macOS (the smallest POSIX allows):
/// a pipe that reports room takes that much at once on every platform.
const INPUT_CHUNK: usize = 512;

/// How the input thread ends the command's input.
enum InputEnd {
    /// Close the pipe: the command reads EOF, and later input fails.
    Close,
    /// Type the terminal's end-of-file character, read from the terminal's
    /// current settings through this duplicate of the PTY master.
    Terminal(Option<InputFd>),
}

/// A descriptor of the command's input: the pipe's write end, or the PTY
/// master.
#[cfg(unix)]
type InputFd = std::os::fd::OwnedFd;
#[cfg(not(unix))]
type InputFd = std::convert::Infallible;

/// The request waits in the queue; nothing of it has been written.
const INPUT_QUEUED: u8 = 0;
/// The input thread took the request; no write of it has started yet.
const INPUT_WRITING: u8 = 1;
/// The waiting writer gave up: the input thread discards what is left and
/// starts no further write.
const INPUT_CANCELLED: u8 = 2;
/// A write of the request started: part of it may have been written.
const INPUT_WROTE: u8 = 3;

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
/// * `last_output` is the time of the most recent output (seeded at spawn)
///   on the monotonic clock, so the worker can enforce an idle timeout that
///   a wall-clock step does not trigger or suspend.
struct Activity {
    seq: AtomicU64,
    /// Milliseconds since [`monotonic_anchor`].
    last_output: AtomicU64,
}

impl Activity {
    fn new(now: std::time::Instant) -> Self {
        Self {
            seq: AtomicU64::new(0),
            last_output: AtomicU64::new(monotonic_ms(now)),
        }
    }

    fn record_output(&self, now: std::time::Instant) {
        self.last_output.store(monotonic_ms(now), Ordering::Relaxed);
    }

    /// Milliseconds from the most recent output to `now`.
    fn idle_ms(&self, now: std::time::Instant) -> u64 {
        monotonic_ms(now).saturating_sub(self.last_output.load(Ordering::Relaxed))
    }
}

/// A fixed point on the monotonic clock that [`Activity`] counts from.
fn monotonic_anchor() -> std::time::Instant {
    static ANCHOR: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    *ANCHOR.get_or_init(std::time::Instant::now)
}

fn monotonic_ms(at: std::time::Instant) -> u64 {
    u64::try_from(at.saturating_duration_since(monotonic_anchor()).as_millis()).unwrap_or(u64::MAX)
}

/// Wall-clock epoch milliseconds, for the timestamps file.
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
        let writer: InputWriter;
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
            writer = InputWriter {
                writer: pty_writer,
                ready: terminal_fd(&*pair.master),
            };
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
            #[cfg(unix)]
            let ready = {
                use std::os::fd::AsFd;
                stdin.as_fd().try_clone_to_owned().ok()
            };
            #[cfg(not(unix))]
            let ready = None;
            writer = InputWriter {
                writer: Box::new(stdin),
                ready,
            };
            input_end = InputEnd::Close;
            readers.push(Box::new(stdout));
            readers.push(Box::new(stderr));
            master = None;
            child = spawned;
        }

        // Grab an independent killer + the pid up front, before `child` is
        // moved behind the mutex the wait thread holds while blocked.
        let killer = child.clone_killer();
        let pid = child.process_id();

        let exit_status: Arc<Mutex<Option<ExitInfo>>> = Arc::new(Mutex::new(None));
        let exit_notify = Arc::new(tokio::sync::Notify::new());
        let reader_done = Arc::new(tokio::sync::Notify::new());
        // Virtual terminal sized to the PTY (no scrollback: a screenshot is a
        // single visible frame). Kept in sync with the PTY via `resize`.
        let screen = Arc::new(Mutex::new(vt100::Parser::new(rows, cols, 0)));
        // Seed the last output at spawn so idle time is measured from start,
        // not from the first byte of output.
        let activity = Arc::new(Activity::new(std::time::Instant::now()));

        // The command runs: a thread that cannot be started stops it, so it
        // never runs unsupervised.
        let input = match spawn_input_writer(writer, input_end) {
            Ok(input) => input,
            Err(error) => {
                discard_child(child);
                return Err(error).context("starting the input thread");
            }
        };
        // One reader thread per output stream (PTY: 1; pipe: stdout + stderr).
        // `reader_done` fires when the last of them drains and sees EOF.
        let remaining = Arc::new(AtomicUsize::new(readers.len()));
        // Pipe mode has two readers: each processes a chunk into the screen
        // and broadcasts it under this lock, so the live screen and the log
        // see the chunks in the same order.
        let order = Arc::new(Mutex::new(()));
        for reader in readers {
            let started = spawn_output_reader(OutputReader {
                reader,
                hub: hub.clone(),
                screen: screen.clone(),
                activity: activity.clone(),
                order: order.clone(),
                remaining: remaining.clone(),
                reader_done: reader_done.clone(),
                translate_newlines,
                // The worker is the terminal of a PTY session and answers its
                // status queries (see `termquery`). Pipes have no terminal.
                // Weak, so the reader does not keep the command's stdin open.
                answer: tty.then(|| input.downgrade()),
            });
            if let Err(error) = started {
                // The readers already started end once the command is gone.
                discard_child(child);
                return Err(error).context("starting an output reader thread");
            }
        }

        // Wait thread: capture exit status when the child finishes and
        // wake any awaiter. It is the last thread: from here on the command
        // is supervised.
        // The child stays reachable here so that it can be stopped if the
        // thread cannot be started.
        let child = Arc::new(Mutex::new(Some(child)));
        let started = {
            let child = child.clone();
            let exit_status = exit_status.clone();
            let exit_notify = exit_notify.clone();
            spawn_thread("babysit-wait", move || {
                let status = {
                    let mut guard = child.lock().unwrap_or_else(|e| e.into_inner());
                    match guard.as_mut() {
                        Some(child) => child.wait(),
                        None => return,
                    }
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
            })
        };
        if let Err(error) = started {
            let child = child.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(child) = child {
                discard_child(child);
            }
            return Err(error).context("starting the wait thread");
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
            .send(InputRequest::unwaited(InputData::Bytes(bytes)))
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
            .send(InputRequest::unwaited(InputData::End))
            .await;
    }

    /// Write `bytes` to the command's stdin as one unit (no other input is
    /// interleaved) and wait up to `timeout` for the write to finish. Fails
    /// when the command closed its input, or when it does not read it within
    /// `timeout`; the part not yet written is then discarded. The input is
    /// written in pieces of at most [`INPUT_CHUNK`] bytes, each only once the
    /// input has room for it, and none is started after the deadline or once
    /// the timeout is reported. A write to a pipe never blocks then; a write
    /// to a terminal can still block with part of its piece taken, and the
    /// rest of that piece reaches the command when it reads again. The error
    /// tells whether any byte may have been written
    /// ([`InputError::may_have_written`]): on a timeout, exactly when a piece
    /// was started.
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
            deadline: Some(deadline.into_std()),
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
            // The input thread reached the deadline first.
            Ok(Ok(InputOutcome {
                result: Err(error), ..
            })) if error.kind() == std::io::ErrorKind::TimedOut => {
                Err(timed_out(progress.load(Ordering::SeqCst) == INPUT_WROTE))
            }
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
                progress.load(Ordering::SeqCst) == INPUT_WROTE,
            )),
            Err(_) => {
                // Cancel it; unless the input thread had started a piece
                // already, it never writes any of it.
                let previous = progress.swap(INPUT_CANCELLED, Ordering::SeqCst);
                Err(timed_out(previous == INPUT_WROTE))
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
        self.activity.idle_ms(std::time::Instant::now())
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
    writer: InputWriter,
    end: InputEnd,
) -> std::io::Result<tokio::sync::mpsc::Sender<InputRequest>> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<InputRequest>(INPUT_QUEUE);
    spawn_thread("babysit-input", move || {
        let mut writer = Some(writer);
        // Whether the last byte the client's input wrote left a line without
        // its line end. Query answers are not the client's input.
        let mut line_open = false;
        while let Some(request) = rx.blocking_recv() {
            let progress = request.progress.as_deref();
            let deadline = request.deadline;
            let (result, written) = match (&request.data, writer.as_mut()) {
                (_, None) => (Err(std::io::ErrorKind::BrokenPipe.into()), 0),
                (InputData::Bytes(bytes), Some(w)) => {
                    let (result, written) = write_input(w, bytes, progress, deadline);
                    if written > 0 {
                        line_open = !matches!(bytes[written - 1], b'\n' | b'\r');
                    }
                    (result, written)
                }
                (InputData::Answer(bytes), Some(w)) => write_input(w, bytes, progress, deadline),
                (InputData::End, Some(w)) => match &end {
                    InputEnd::Close => {
                        writer = None;
                        (Ok(()), 0)
                    }
                    InputEnd::Terminal(fd) => {
                        let eof = terminal_eof(fd.as_ref(), line_open);
                        line_open = false;
                        write_input(w, &eof, progress, deadline)
                    }
                },
            };
            if let Some(reply) = request.reply {
                let _ = reply.send(InputOutcome { result, written });
            }
        }
    })?;
    Ok(tx)
}

/// The command's input, as the input thread writes it.
struct InputWriter {
    writer: Box<dyn Write + Send>,
    /// A duplicate of the descriptor `writer` writes to, polled for room
    /// before each write ([`wait_writable`]). Dropped with `writer`, so
    /// closing a pipe closes it for good. `None` when it cannot be had:
    /// writes then block until the command reads.
    ready: Option<InputFd>,
}

/// Start a thread. Unlike `thread::spawn`, failing to (the OS refuses a
/// thread) is an error to handle, not a panic.
fn spawn_thread(name: &str, body: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    #[cfg(test)]
    if tests::fail_this_thread_spawn() {
        return Err(std::io::Error::other(
            "thread spawn failure injected by a test",
        ));
    }
    thread::Builder::new()
        .name(name.into())
        .spawn(body)
        .map(drop)
}

/// A duplicate of the PTY master, so the input thread can read the terminal's
/// settings (and poll it for room) for as long as it runs. `None` when it
/// cannot be had; the default end-of-file character is used then.
#[cfg(unix)]
fn terminal_fd(master: &dyn MasterPty) -> Option<InputFd> {
    use std::os::fd::BorrowedFd;
    let fd = master.as_raw_fd()?;
    // SAFETY: `master` owns `fd` and keeps it open for this call.
    unsafe { BorrowedFd::borrow_raw(fd) }
        .try_clone_to_owned()
        .ok()
}

#[cfg(not(unix))]
fn terminal_fd(_master: &dyn MasterPty) -> Option<InputFd> {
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
fn terminal_eof(fd: Option<&InputFd>, line_open: bool) -> Vec<u8> {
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
fn terminal_veof(fd: Option<&InputFd>) -> Option<u8> {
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
fn terminal_veof(_fd: Option<&InputFd>) -> Option<u8> {
    Some(DEFAULT_VEOF)
}

/// Write `data` in pieces of at most [`INPUT_CHUNK`] bytes, each once the
/// input has room, until the request's `deadline` or its cancellation;
/// returns the outcome and how many bytes were written. A timed-out or
/// cancelled write fails with `TimedOut`.
fn write_input(
    input: &mut InputWriter,
    data: &[u8],
    progress: Option<&AtomicU8>,
    deadline: Option<std::time::Instant>,
) -> (std::io::Result<()>, usize) {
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
        return (Err(input_timed_out()), 0);
    }
    let mut written = 0;
    while written < data.len() {
        if let Err(error) = wait_writable(input.ready.as_ref(), progress, deadline)
            .and_then(|()| start_piece(progress, deadline))
        {
            return (Err(error), written);
        }
        let end = data.len().min(written + INPUT_CHUNK);
        match input.writer.write(&data[written..end]) {
            Ok(0) => return (Err(std::io::ErrorKind::WriteZero.into()), written),
            Ok(n) => written += n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return (Err(error), written),
        }
    }
    (input.writer.flush(), written)
}

/// The error of an input write that reached its deadline or was cancelled.
fn input_timed_out() -> std::io::Error {
    std::io::ErrorKind::TimedOut.into()
}

/// Claim the start of the next piece of a write, right before it: fails with
/// `TimedOut` once the `deadline` passed or the waiting writer gave up. The
/// claim and the waiting writer's cancellation are one atomic exchange each,
/// so a piece starts only if the waiter will report it as possibly written
/// ([`INPUT_WROTE`]), and none starts after the waiter reported a timeout.
fn start_piece(
    progress: Option<&AtomicU8>,
    deadline: Option<std::time::Instant>,
) -> std::io::Result<()> {
    if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
        return Err(input_timed_out());
    }
    match progress {
        Some(progress) => match progress.compare_exchange(
            INPUT_WRITING,
            INPUT_WROTE,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) | Err(INPUT_WROTE) => Ok(()),
            // Cancelled.
            Err(_) => Err(input_timed_out()),
        },
        None => Ok(()),
    }
}

/// How often a wait for room in the input checks whether its writer gave up.
const INPUT_CANCEL_CHECK: Duration = Duration::from_millis(50);

/// Wait until `ready` (the input's descriptor) has room for a write, or fail
/// with `TimedOut` at the `deadline` or once the waiting writer gave up
/// (`progress` is [`INPUT_CANCELLED`]). A descriptor in an error state counts
/// as ready: the write reports the error. Without a descriptor only the
/// deadline and the cancellation are checked.
fn wait_writable(
    ready: Option<&InputFd>,
    progress: Option<&AtomicU8>,
    deadline: Option<std::time::Instant>,
) -> std::io::Result<()> {
    loop {
        if progress.is_some_and(|progress| progress.load(Ordering::SeqCst) == INPUT_CANCELLED) {
            return Err(input_timed_out());
        }
        // How long to wait before checking again; `None` waits for room.
        let slice = match deadline {
            Some(deadline) => {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return Err(input_timed_out());
                }
                Some(left.min(INPUT_CANCEL_CHECK))
            }
            None => progress.is_some().then_some(INPUT_CANCEL_CHECK),
        };
        #[cfg(unix)]
        {
            use nix::errno::Errno;
            use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
            use std::os::fd::AsFd;
            let Some(fd) = ready else {
                return Ok(());
            };
            let timeout = match slice {
                // Round up, so a wait never spins on a zero timeout.
                Some(slice) => PollTimeout::try_from(slice.as_millis().max(1) as i32)
                    .unwrap_or(PollTimeout::MAX),
                None => PollTimeout::NONE,
            };
            let mut fds = [PollFd::new(fd.as_fd(), PollFlags::POLLOUT)];
            match poll(&mut fds, timeout) {
                Ok(0) | Err(Errno::EINTR) => {}
                Ok(_) => return Ok(()),
                Err(error) => return Err(error.into()),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (ready, slice);
            return Ok(());
        }
    }
}

/// One output stream of a pane and what its reader thread feeds.
struct OutputReader {
    reader: Box<dyn Read + Send>,
    hub: Arc<OutputHub>,
    screen: Arc<Mutex<vt100::Parser>>,
    activity: Arc<Activity>,
    /// Shared by the pane's readers: held while a chunk is processed into the
    /// screen and broadcast, so both see the chunks in one order.
    order: Arc<Mutex<()>>,
    remaining: Arc<AtomicUsize>,
    reader_done: Arc<tokio::sync::Notify>,
    translate_newlines: bool,
    answer: Option<tokio::sync::mpsc::WeakSender<InputRequest>>,
}

/// Pump one output stream to the hub + log on its own blocking thread. When
/// the last live reader (`remaining` reaching zero) sees EOF, fire
/// `reader_done` so shutdown can wait for the final bytes. With `answer`, the
/// stream is a terminal's and the reader answers the command's status queries
/// through the pane's input queue.
fn spawn_output_reader(stream: OutputReader) -> std::io::Result<()> {
    let OutputReader {
        mut reader,
        hub,
        screen,
        activity,
        order,
        remaining,
        reader_done,
        translate_newlines,
        answer,
    } = stream;
    spawn_thread("babysit-output", move || {
        let mut buf = [0u8; 8192];
        let mut queries = crate::termquery::QueryScanner::default();
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    activity.record_output(std::time::Instant::now());
                    // Not the screen lock: a screenshot must not wait for the
                    // log write in `broadcast`.
                    let _order = order.lock().unwrap_or_else(|e| e.into_inner());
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
    })
}

/// Queue the answer to a status query as input, behind input already queued.
/// Never waits: the reader must keep draining output, and a command that does
/// not read its input while the queue is full goes without the answer.
fn answer_query(input: &tokio::sync::mpsc::WeakSender<InputRequest>, reply: Vec<u8>) {
    if let Some(input) = input.upgrade() {
        let _ = input.try_send(InputRequest::unwaited(InputData::Answer(reply)));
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
        hub.settle_for_test();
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
        hub.settle_for_test();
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
        hub.settle_for_test();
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
        hub.settle_for_test();
        assert_eq!(std::fs::read(&path).unwrap(), b"still captured");
        assert!(hub.capture.lock().unwrap().timestamps.is_none());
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
        hub.capture.lock().unwrap().timestamps = Some(File::open(&path).unwrap());
        hub.broadcast(b"first");
        hub.settle_for_test();
        assert!(hub.capture.lock().unwrap().timestamps.is_none());
        hub.broadcast(b"second");
        hub.settle_for_test();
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
        hub.settle_for_test();
        let mut resumed = hub.subscribe_resumable(Some(1)).unwrap();
        assert_eq!(resumed.snapshot_end, 3);
        assert!(resumed.backlog.is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), b"abc");

        hub.broadcast(b"de");
        let live = chunk(resumed.output.recv().await);
        assert_eq!(live.offset, 3);
        assert_eq!(&*live.data, b"de");

        let fresh = hub.subscribe_resumable(None).unwrap();
        let backlog = fresh.backlog_joined().unwrap();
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

    /// Wait until `done` holds for the capture state.
    fn wait_for_capture(hub: &OutputHub, done: impl Fn(Option<CaptureProblem>) -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !done(hub.capture_problem()) {
            assert!(
                std::time::Instant::now() < deadline,
                "capture state did not change"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// A failed log write is retried by the writer on its own, without more
    /// output, so the log is an exact copy of the output once writes
    /// succeed again; meanwhile a resume gets the unwritten part from memory.
    #[tokio::test]
    async fn a_failed_log_write_is_retried_without_more_output() {
        let dir = test_log_dir();
        let path = dir.join("output.log");
        let hub = OutputHub::new();
        hub.set_retry_for_test(Duration::from_millis(20));
        hub.configure_log(&path).unwrap();
        hub.broadcast(b"one ");
        hub.settle_for_test();
        break_log(&hub, &path);
        hub.broadcast(b"two ");
        hub.settle_for_test();
        assert!(matches!(
            hub.capture_problem(),
            Some(CaptureProblem {
                failing: Some(Failing { offset: 4, .. }),
                lost: None,
            })
        ));
        // The change is announced for the note.
        tokio::time::timeout(Duration::from_secs(1), hub.capture_changed())
            .await
            .unwrap();
        hub.broadcast(b"three ");
        assert!(hub.subscribe_resumable(None).is_ok());
        // The log part from disk, the rest from memory.
        let resumed = hub.subscribe_resumable(Some(0)).unwrap();
        assert_eq!(resumed.snapshot_end, 4);
        let tail = resumed.backlog_joined().unwrap();
        assert_eq!((tail.offset, &*tail.data), (4, &b"two three "[..]));

        repair_log(&hub, &path);
        wait_for_capture(&hub, |problem| problem.is_none());
        assert_eq!(std::fs::read(&path).unwrap(), b"one two three ");
        assert!(hub.subscribe_resumable(Some(0)).unwrap().backlog.is_empty());

        // A restart configures the log again: offsets must not move.
        hub.configure_log(&path).unwrap();
        hub.broadcast(b"!");
        hub.settle_for_test();
        assert_eq!(hub.subscribe_resumable(None).unwrap().snapshot_end, 15);
        assert_eq!(std::fs::read(&path).unwrap(), b"one two three !");
        drop(hub);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Output past the memory bound is dropped oldest first. Once writes
    /// succeed, the log gets a hole for it, recorded in output.gaps.jsonl,
    /// and later output keeps its exact offsets.
    #[tokio::test]
    async fn output_past_the_memory_bound_leaves_a_recorded_hole() {
        let dir = test_log_dir();
        let path = dir.join("output.log");
        let hub = OutputHub::new();
        // The writer retries only when poked.
        hub.set_retry_for_test(Duration::from_secs(600));
        hub.configure_log(&path).unwrap();
        hub.broadcast(b"kept");
        hub.settle_for_test();
        break_log(&hub, &path);
        hub.broadcast(b"aaaa");
        hub.settle_for_test();
        hub.set_pending_cap_for_test(10);
        hub.broadcast(b"bbbb");
        hub.broadcast(b"cccc");
        hub.broadcast(b"dddd");
        let problem = hub.capture_problem().unwrap();
        assert!(problem.failing.is_some());
        let lost = problem.lost.unwrap();
        assert_eq!((lost.bytes, lost.ranges, lost.ends_at), (8, 1, None));
        assert!(problem_text_mentions(&hub, "output.gaps.jsonl"));
        let error = hub.subscribe_resumable(Some(6)).err().unwrap();
        assert!(
            format!("{error:#}").contains("from byte 4 to 12 was lost"),
            "{error:#}"
        );
        let resumed = hub.subscribe_resumable(Some(12)).unwrap();
        assert_eq!(&*resumed.backlog_joined().unwrap().data, b"ccccdddd");

        repair_log(&hub, &path);
        hub.poke_for_test();
        wait_for_capture(&hub, |problem| {
            problem.is_some_and(|p| p.failing.is_none() && p.lost.is_some())
        });
        let mut expected = b"kept".to_vec();
        expected.extend([0; 8]);
        expected.extend(b"ccccdddd");
        assert_eq!(std::fs::read(&path).unwrap(), expected);
        assert_eq!(
            std::fs::read_to_string(dir.join("output.gaps.jsonl")).unwrap(),
            "[4,12]\n"
        );
        hub.broadcast(b"e");
        hub.settle_for_test();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 21);
        assert!(hub.subscribe_resumable(Some(0)).unwrap().backlog.is_empty());
        drop(hub);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn problem_text_mentions(hub: &OutputHub, text: &str) -> bool {
        hub.capture_problem()
            .is_some_and(|problem| problem.to_string().contains(text))
    }

    /// At the end of the session the writer tries once more; what it cannot
    /// write is lost, and the problem says where the log ends.
    #[test]
    fn finishing_capture_tries_once_more_then_reports_where_the_log_ends() {
        let dir = test_log_dir();
        let path = dir.join("output.log");
        let hub = OutputHub::new();
        hub.configure_log(&path).unwrap();
        break_log(&hub, &path);
        hub.broadcast(b"lost");
        hub.settle_for_test();
        let problem = hub.finish_capture_blocking().unwrap();
        assert_eq!(problem.failing, None);
        let lost = problem.lost.unwrap();
        assert_eq!((lost.bytes, lost.ranges, lost.ends_at), (4, 0, Some(0)));
        // Nothing is queued after the end.
        hub.broadcast(b"late");
        assert!(hub.inner.lock().unwrap().pending.is_empty());

        let hub = OutputHub::new();
        hub.configure_log(&path).unwrap();
        break_log(&hub, &path);
        hub.broadcast(b"saved");
        hub.settle_for_test();
        repair_log(&hub, &path);
        assert_eq!(hub.finish_capture_blocking(), None);
        assert_eq!(std::fs::read(&path).unwrap(), b"saved");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// While the writer is behind, the output past the log is read from
    /// memory; a lost range is reported as such, and what the log has is
    /// left to the log.
    #[test]
    fn output_past_the_log_is_read_from_memory() {
        let dir = test_log_dir();
        let path = dir.join("output.log");
        let hub = OutputHub::new();
        hub.set_retry_for_test(Duration::from_secs(600));
        hub.configure_log(&path).unwrap();
        hub.broadcast(b"disk");
        hub.settle_for_test();
        break_log(&hub, &path);
        hub.broadcast(b"aaaa");
        hub.settle_for_test();
        hub.set_pending_cap_for_test(10);
        hub.broadcast(b"bbbb");
        hub.broadcast(b"cccc");
        hub.broadcast(b"dddd");
        assert_eq!(hub.output_end(), 20);
        assert_eq!(hub.read_memory(0, 100), (MemoryRead::OnDisk, 20));
        assert_eq!(hub.read_memory(5, 100), (MemoryRead::Lost { end: 12 }, 20));
        assert_eq!(
            hub.read_memory(13, 100),
            (MemoryRead::Data(b"cccdddd".to_vec()), 20)
        );
        assert_eq!(
            hub.read_memory(13, 2),
            (MemoryRead::Data(b"cc".to_vec()), 20)
        );
        assert_eq!(hub.read_memory(20, 100), (MemoryRead::Data(Vec::new()), 20));
        assert_eq!(
            hub.read_memory(u64::MAX, 0),
            (MemoryRead::Data(Vec::new()), 20)
        );
        drop(hub);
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

    thread_local! {
        /// Fail the Nth next thread spawn on this thread (0: the next one).
        static FAIL_THREAD_SPAWN: std::cell::Cell<Option<usize>> =
            const { std::cell::Cell::new(None) };
    }

    pub(super) fn fail_this_thread_spawn() -> bool {
        FAIL_THREAD_SPAWN.with(|countdown| match countdown.get() {
            Some(0) => {
                countdown.set(None);
                true
            }
            Some(n) => {
                countdown.set(Some(n - 1));
                false
            }
            None => false,
        })
    }

    /// A thread that cannot be started after the command started makes
    /// `spawn` fail and stops the command, instead of panicking with the
    /// command left running unsupervised.
    #[test]
    fn a_thread_that_cannot_be_started_stops_the_command() {
        // Pipe: input, stdout, stderr and wait threads; PTY: one reader.
        for (tty, threads) in [(false, 4), (true, 3)] {
            for fail_at in 0..threads {
                let dir = test_log_dir();
                let marker = dir.join("started");
                let script = format!("sleep 0.3; touch {}", marker.display());
                FAIL_THREAD_SPAWN.with(|countdown| countdown.set(Some(fail_at)));
                let spawned = Pane::spawn(
                    &["sh".into(), "-c".into(), script],
                    24,
                    80,
                    &[],
                    None,
                    OutputHub::new(),
                    tty,
                );
                let injected = FAIL_THREAD_SPAWN
                    .with(|countdown| countdown.take())
                    .is_none();
                assert!(injected, "fewer threads than expected (tty={tty})");
                let error = spawned.err().expect("spawn succeeded without a thread");
                assert!(format!("{error:#}").contains("injected"), "{error:#}");
                std::thread::sleep(Duration::from_millis(800));
                assert!(
                    !marker.exists(),
                    "the command kept running (tty={tty}, thread {fail_at})"
                );
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    /// The last number in `text`.
    fn last_number(text: &str) -> Option<u64> {
        text.split(|c: char| !c.is_ascii_digit())
            .rfind(|word| !word.is_empty())?
            .parse()
            .ok()
    }

    /// A send that times out stops writing at its deadline: the command does
    /// not get the rest of the text when it reads again. It gets at most what
    /// its input buffer held at the deadline. A send that then finds no room
    /// at all reports that it wrote nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_timed_out_send_writes_nothing_more_after_its_deadline() {
        // Reads nothing for two seconds, then counts what arrives within a
        // second.
        let count = "sleep 2; exec 3<&0; (cat <&3 & p=$!; sleep 1; kill $p) | wc -c";
        for (tty, bound) in [(false, 64 * 1024 + INPUT_CHUNK), (true, 256 * 1024)] {
            let hub = OutputHub::new();
            let mut output = hub.subscribe();
            let script = if tty {
                // Raw: the terminal passes every byte on, without echo.
                format!("stty raw -echo; echo ready; {count}")
            } else {
                format!("echo ready; {count}")
            };
            let pane = Pane::spawn(
                &["sh".into(), "-c".into(), script],
                24,
                80,
                &[],
                None,
                hub,
                tty,
            )
            .unwrap();
            let mut seen = Vec::new();
            while !String::from_utf8_lossy(&seen).contains("ready") {
                let item = tokio::time::timeout(Duration::from_secs(5), output.recv())
                    .await
                    .unwrap();
                seen.extend_from_slice(&chunk(item).data);
            }
            let error = pane
                .send_input(vec![b'a'; 1 << 20], Duration::from_millis(200))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("timed out"), "{error}");
            assert!(error.may_have_written());
            let error = pane
                .send_input(b"x".to_vec(), Duration::from_millis(200))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("timed out"), "{error}");
            assert!(!error.may_have_written(), "tty={tty}: no room, no piece");
            let (rest, _) = output_until_exit(&pane, &mut output).await;
            seen.extend_from_slice(&rest);
            let text = String::from_utf8_lossy(&seen);
            let received = last_number(&text).unwrap_or_else(|| panic!("no count: {text:?}"));
            assert!(
                received as usize <= bound,
                "tty={tty}: {received} bytes arrived after a send timed out"
            );
        }
    }

    /// A writer that collects what is written to it.
    struct Collect(Arc<Mutex<Vec<u8>>>);

    impl Write for Collect {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The worker's answers to status queries are not the client's input:
    /// one written after the last line does not make the end of input type
    /// an extra line end.
    #[tokio::test]
    async fn query_answers_do_not_open_a_line() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let input = spawn_input_writer(
            InputWriter {
                writer: Box::new(Collect(written.clone())),
                ready: None,
            },
            InputEnd::Terminal(None),
        )
        .unwrap();
        for data in [
            InputData::Bytes(b"data\n".to_vec()),
            InputData::Answer(b"\x1b[1;1R".to_vec()),
        ] {
            input.send(InputRequest::unwaited(data)).await.unwrap();
        }
        let (reply, outcome) = tokio::sync::oneshot::channel();
        input
            .send(InputRequest {
                reply: Some(reply),
                ..InputRequest::unwaited(InputData::End)
            })
            .await
            .unwrap();
        outcome.await.unwrap().result.unwrap();
        assert_eq!(*written.lock().unwrap(), b"data\n\x1b[1;1R\x04");
    }

    /// A piece is claimed right before its write: not after the deadline,
    /// not after the waiting writer gave up, and a claimed piece is visible
    /// to the waiter as a started write.
    #[test]
    fn a_piece_starts_only_before_the_deadline_and_any_cancellation() {
        let now = std::time::Instant::now();
        let later = Some(now + Duration::from_secs(60));
        let progress = AtomicU8::new(INPUT_WRITING);
        let past = Some(now.checked_sub(Duration::from_millis(1)).unwrap_or(now));
        assert!(start_piece(Some(&progress), past).is_err());
        assert_eq!(progress.load(Ordering::SeqCst), INPUT_WRITING);
        start_piece(Some(&progress), later).unwrap();
        assert_eq!(progress.load(Ordering::SeqCst), INPUT_WROTE);
        start_piece(Some(&progress), later).unwrap();
        assert_eq!(progress.load(Ordering::SeqCst), INPUT_WROTE);
        progress.store(INPUT_CANCELLED, Ordering::SeqCst);
        assert!(start_piece(Some(&progress), later).is_err());
        assert_eq!(progress.load(Ordering::SeqCst), INPUT_CANCELLED);
        // Unwaited input has no deadline and cannot be cancelled.
        start_piece(None, None).unwrap();

        // A write whose deadline passed before its first piece writes
        // nothing and leaves no trace of a started write.
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut input = InputWriter {
            writer: Box::new(Collect(written.clone())),
            ready: None,
        };
        let progress = AtomicU8::new(INPUT_QUEUED);
        let (result, count) = write_input(&mut input, b"text", Some(&progress), Some(now));
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(count, 0);
        assert_eq!(progress.load(Ordering::SeqCst), INPUT_WRITING);
        assert!(written.lock().unwrap().is_empty());
    }

    /// A waited-for write that never got room started no piece, so the
    /// waiter that gives up on it finds nothing possibly written (and the
    /// input thread then writes none of it).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_write_that_never_had_room_is_reported_as_not_written() {
        let (mut pipe_reader, pipe_writer) = std::io::pipe().unwrap();
        let ready = std::os::fd::OwnedFd::from(pipe_writer.try_clone().unwrap());
        let input = spawn_input_writer(
            InputWriter {
                writer: Box::new(pipe_writer),
                ready: Some(ready),
            },
            InputEnd::Close,
        )
        .unwrap();
        let request = |data: &[u8], timeout: Duration| {
            let (reply, outcome) = tokio::sync::oneshot::channel();
            let progress = Arc::new(AtomicU8::new(INPUT_QUEUED));
            let request = InputRequest {
                data: InputData::Bytes(data.to_vec()),
                reply: Some(reply),
                progress: Some(progress.clone()),
                deadline: Some(std::time::Instant::now() + timeout),
            };
            (request, outcome, progress)
        };
        // Fill the pipe: this write stops at its deadline, in part written.
        // A write that ignores its deadline blocks on the full pipe, so the
        // wait is bounded to fail instead of hang.
        let (fill, outcome, progress) = request(&vec![b'a'; 1 << 20], Duration::from_millis(200));
        input.send(fill).await.unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(5), outcome)
            .await
            .expect("the filling write did not stop at its deadline")
            .unwrap();
        assert_eq!(
            outcome.result.unwrap_err().kind(),
            std::io::ErrorKind::TimedOut
        );
        assert!(outcome.written > 0 && outcome.written < 1 << 20);
        assert_eq!(progress.load(Ordering::SeqCst), INPUT_WROTE);
        let filled = outcome.written;

        // The next write waits for room; its waiter gives up first.
        let (blocked, outcome, progress) = request(b"more", Duration::from_secs(60));
        input.send(blocked).await.unwrap();
        let taken = tokio::time::Instant::now() + Duration::from_secs(5);
        while progress.load(Ordering::SeqCst) == INPUT_QUEUED {
            assert!(
                tokio::time::Instant::now() < taken,
                "the input thread did not take the request"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            progress.swap(INPUT_CANCELLED, Ordering::SeqCst),
            INPUT_WRITING
        );
        let outcome = tokio::time::timeout(Duration::from_secs(5), outcome)
            .await
            .expect("the cancelled write was not reported")
            .unwrap();
        assert_eq!(
            outcome.result.unwrap_err().kind(),
            std::io::ErrorKind::TimedOut
        );
        assert_eq!(outcome.written, 0);
        // The pipe reaches its end once the input thread ends and closes its
        // ends. On a plain thread, not `spawn_blocking`: a runtime waits for
        // its blocking tasks when it drops, so a stuck drain would hang the
        // failing test.
        drop(input);
        let drained = within_for(
            Duration::from_secs(5),
            "the input thread did not end after its pane was dropped",
            move || {
                let mut data = Vec::new();
                pipe_reader.read_to_end(&mut data).unwrap();
                data
            },
        );
        assert_eq!(drained.len(), filled);
        assert!(drained.iter().all(|&byte| byte == b'a'));
    }

    /// Run `check` on another thread; fail if it does not finish in time
    /// (it waits for a lock held across a stuck disk write).
    fn within<T: Send + 'static>(check: impl FnOnce() -> T + Send + 'static) -> T {
        within_for(
            Duration::from_secs(2),
            "blocked behind a stuck log write",
            check,
        )
    }

    /// Run `check` on another thread; fail with `what` if it does not finish
    /// within `limit`. The thread is left behind on failure.
    fn within_for<T: Send + 'static>(
        limit: Duration,
        what: &str,
        check: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(check());
        });
        rx.recv_timeout(limit).expect(what)
    }

    /// A log write that blocks (a stalled disk) blocks only the writer:
    /// output is still broadcast, subscribing, resuming and the capture state
    /// answer at once, and a resume gets the output not yet on disk from
    /// memory.
    #[cfg(unix)]
    #[test]
    fn a_stuck_log_write_does_not_block_the_hub() {
        let dir = test_log_dir();
        let path = dir.join("output.log");
        let hub = OutputHub::new();
        hub.configure_log(&path).unwrap();
        hub.broadcast(b"on disk");
        hub.settle_for_test();
        // The log is now a pipe nobody reads: a large write blocks.
        let (mut pipe_reader, pipe_writer) = std::io::pipe().unwrap();
        hub.capture.lock().unwrap().log = Some(File::from(std::os::fd::OwnedFd::from(pipe_writer)));
        let stuck = 256 * 1024;
        within({
            let hub = hub.clone();
            move || hub.broadcast(&vec![b'x'; stuck])
        });
        // Let the writer block on the pipe.
        thread::sleep(Duration::from_millis(50));
        assert!(
            hub.inner.lock().unwrap().in_flight > 0,
            "the write did not block"
        );

        let checked = within({
            let hub = hub.clone();
            move || {
                hub.broadcast(b"more");
                let fresh = hub.subscribe_resumable(None).unwrap();
                assert_eq!(fresh.backlog_joined().unwrap().offset, 0);
                // Replay "on disk" from the log, the rest from memory.
                let resumed = hub.subscribe_resumable(Some(2)).unwrap();
                assert_eq!(resumed.snapshot_end, 7);
                let tail = resumed.backlog_joined().unwrap();
                assert_eq!((tail.offset, tail.data.len()), (7, stuck + 4));
                // A resume past the log's end needs no log at all.
                let resumed = hub.subscribe_resumable(Some(10)).unwrap();
                assert_eq!(resumed.snapshot_end, 10);
                let tail = resumed.backlog_joined().unwrap();
                assert_eq!((tail.offset, tail.data.len()), (10, stuck + 1));
                drop(hub.subscribe());
                hub.capture_problem()
            }
        });
        assert_eq!(checked, None);

        let drained = thread::spawn(move || {
            let mut data = Vec::new();
            pipe_reader.read_to_end(&mut data).unwrap();
            data.len()
        });
        hub.settle_for_test();
        // Close the pipe so the reader sees its end.
        hub.capture.lock().unwrap().log = None;
        assert_eq!(drained.join().unwrap(), stuck + 4);
        assert_eq!(hub.inner.lock().unwrap().log_end, 7 + stuck as u64 + 4);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The two output readers of a pipe session put chunks into the live
    /// screen in the order of the log, so the live screenshot and the one
    /// rendered from the log after exit agree.
    #[tokio::test]
    async fn pipe_screen_and_log_agree_on_chunk_order() {
        let dir = test_log_dir();
        let log = dir.join("output.log");
        let hub = OutputHub::new();
        let mut output = hub.subscribe();
        let script = "i=0; while [ $i -lt 2000 ]; do echo o$i; echo e$i >&2; i=$((i+1)); done";
        let pane = Pane::spawn(
            &["sh".into(), "-c".into(), script.into()],
            24,
            80,
            &[],
            Some(&log),
            hub.clone(),
            false,
        )
        .unwrap();
        output_until_exit(&pane, &mut output).await;
        // The writer may still be writing the log, as a session's end waits
        // for it before reading the log.
        assert_eq!(hub.finish_capture().await, None);
        let live = pane.screenshot(ShotFormat::Plain, false);
        let logged = std::fs::read(&log).unwrap();
        let replayed = crate::render::render_log_sized(
            &logged,
            Some((80, 24)),
            false,
            ShotFormat::Plain,
            false,
        );
        assert_eq!(live["text"], replayed["text"]);
        assert!(live["text"].as_str().unwrap().contains("1999"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Idle time is measured on the monotonic clock: only the instants given
    /// count, so a wall-clock step cannot change it.
    #[test]
    fn idle_time_comes_from_the_monotonic_clock() {
        monotonic_anchor();
        let start = std::time::Instant::now();
        let activity = Activity::new(start);
        assert_eq!(activity.idle_ms(start + Duration::from_secs(5)), 5000);
        activity.record_output(start + Duration::from_secs(7));
        assert_eq!(activity.idle_ms(start + Duration::from_millis(7250)), 250);
        // A time before the last output is not negative idle time.
        assert_eq!(activity.idle_ms(start), 0);
    }
}
