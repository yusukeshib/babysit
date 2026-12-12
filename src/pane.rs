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
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// Maximum bytes of recent PTY output retained for replay to a freshly
/// attached client, so attaching shows the current screen/context. Older
/// output is still on disk in the session log.
const BACKLOG_CAP: usize = 1 << 20; // 1 MiB

/// Fans PTY output out to attached clients and keeps a bounded backlog so a
/// newly attached client can be caught up. The backlog and client list share
/// one lock, so `subscribe` snapshots the backlog and registers atomically —
/// a client sees the backlog then live output with no gap and no duplicate.
#[derive(Default)]
pub struct OutputHub {
    inner: Mutex<HubInner>,
}

#[derive(Clone, Debug)]
pub struct OutputChunk {
    pub offset: u64,
    pub data: Vec<u8>,
}

pub struct ResumeSubscription {
    pub output: UnboundedReceiver<OutputChunk>,
    pub snapshot_end: u64,
    pub backlog: Option<OutputChunk>,
}

#[derive(Default)]
struct HubInner {
    backlog: VecDeque<u8>,
    backlog_start: u64,
    next_offset: u64,
    log: Option<File>,
    timestamps: Option<File>,
    log_error: Option<String>,
    clients: Vec<UnboundedSender<Vec<u8>>>,
    resume_clients: Vec<UnboundedSender<OutputChunk>>,
}

impl OutputHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Configure the append-only log once. All output readers write through
    /// the hub so pipe-mode stdout/stderr have one total order and offsets map
    /// exactly to bytes in the persisted log.
    pub fn configure_log(&self, path: &Path) -> std::io::Result<()> {
        let mut g = self
            .inner
            .lock()
            .map_err(|_| std::io::Error::other("output hub poisoned"))?;
        if g.log.is_none() {
            let file = OpenOptions::new().create(true).append(true).open(path)?;
            g.next_offset = file.metadata()?.len();
            g.backlog_start = g.next_offset;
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
            g.log_error = None;
        }
        Ok(())
    }

    /// Append a chunk to the log/backlog and push it to every attached client.
    pub fn broadcast(&self, data: &[u8]) {
        let Ok(mut g) = self.inner.lock() else {
            return;
        };
        let offset = g.next_offset;
        let timestamp = now_ms();
        let captured = if let Some(log) = g.log.as_mut() {
            match log.write_all(data) {
                Ok(()) => true,
                Err(error) => {
                    g.log_error = Some(error.to_string());
                    g.log = None;
                    g.timestamps = None;
                    false
                }
            }
        } else {
            false
        };
        if captured && let Some(timestamps) = g.timestamps.as_mut() {
            // Format first so an unbuffered file does not write each fragment.
            let row = format!("[{offset},{},{timestamp}]\n", data.len());
            if timestamps.write_all(row.as_bytes()).is_err() {
                // Metadata is optional: never interrupt raw capture or delivery.
                g.timestamps = None;
            }
        }
        g.next_offset = g.next_offset.saturating_add(data.len() as u64);
        g.backlog.extend(data);
        let overflow = g.backlog.len().saturating_sub(BACKLOG_CAP);
        if overflow > 0 {
            g.backlog.drain(..overflow);
            g.backlog_start = g.backlog_start.saturating_add(overflow as u64);
        }
        if !g.clients.is_empty() {
            let bytes = data.to_vec();
            g.clients.retain(|tx| tx.send(bytes.clone()).is_ok());
        }
        if !g.resume_clients.is_empty() {
            let chunk = OutputChunk {
                offset,
                data: data.to_vec(),
            };
            g.resume_clients.retain(|tx| tx.send(chunk.clone()).is_ok());
        }
    }

    /// Register a legacy client. It receives bounded backlog then live bytes.
    pub fn subscribe(&self) -> UnboundedReceiver<Vec<u8>> {
        let (tx, rx) = unbounded_channel();
        if let Ok(mut g) = self.inner.lock() {
            if !g.backlog.is_empty() {
                let snapshot: Vec<u8> = g.backlog.iter().copied().collect();
                let _ = tx.send(snapshot);
            }
            g.clients.push(tx);
        }
        rx
    }

    /// Atomically capture the current end and subscribe to subsequent chunks.
    /// A fresh client also receives the bounded backlog with its true offset;
    /// resumed clients replay the older range from output.log before draining
    /// the queued live receiver.
    pub fn subscribe_resumable(&self, since: Option<u64>) -> Result<ResumeSubscription> {
        let (tx, rx) = unbounded_channel();
        let mut g = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("output hub poisoned"))?;
        if let Some(error) = &g.log_error {
            anyhow::bail!("output log is unavailable for resume: {error}");
        }
        if since.is_some_and(|offset| offset > g.next_offset) {
            anyhow::bail!("resume offset is beyond output end");
        }
        let backlog = if since.is_none() && !g.backlog.is_empty() {
            Some(OutputChunk {
                offset: g.backlog_start,
                data: g.backlog.iter().copied().collect(),
            })
        } else {
            None
        };
        let snapshot_end = g.next_offset;
        g.resume_clients.push(tx);
        Ok(ResumeSubscription {
            output: rx,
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
    bytes: Vec<u8>,
    /// Where the outcome goes, for writers that wait for it (`send`).
    reply: Option<tokio::sync::oneshot::Sender<std::io::Result<()>>>,
    /// Set when the waiting writer gave up: the rest is discarded.
    cancelled: Option<Arc<AtomicBool>>,
}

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
                .with_context(|| format!("spawning {:?}", cmd))?;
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
            master = Some(Mutex::new(pair.master));
            child = spawned;
        } else {
            use std::process::{Command, Stdio};
            let mut c = Command::new(&cmd[0]);
            c.args(&cmd[1..]);
            if let Ok(cwd) = std::env::current_dir() {
                c.current_dir(cwd);
            }
            for (k, v) in extra_env {
                c.env(k, v);
            }
            c.env_remove(crate::run::WORKER_ENV_VAR);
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
            let mut spawned = c.spawn().with_context(|| format!("spawning {:?}", cmd))?;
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
            );
        }
        let input = spawn_input_writer(writer);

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

    /// Queue raw bytes (typed characters from an attached client) for the
    /// command's stdin without waiting for the write. Waits only while the
    /// input queue is full, which pushes back on the client. Write errors are
    /// not reported: a keystroke has nobody to report to.
    pub async fn queue_input(&self, bytes: Vec<u8>) {
        let _ = self
            .input
            .send(InputRequest {
                bytes,
                reply: None,
                cancelled: None,
            })
            .await;
    }

    /// Write `bytes` to the command's stdin as one unit (no other input is
    /// interleaved) and wait up to `timeout` for the write to finish. Fails
    /// when the command closed its input, or when it does not read it within
    /// `timeout`; the part not yet written is then discarded.
    pub async fn send_input(&self, bytes: Vec<u8>, timeout: Duration) -> Result<()> {
        let (reply, outcome) = tokio::sync::oneshot::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let request = InputRequest {
            bytes,
            reply: Some(reply),
            cancelled: Some(cancelled.clone()),
        };
        let result = tokio::time::timeout(timeout, async {
            self.input
                .send(request)
                .await
                .map_err(|_| anyhow::anyhow!("the command's input is closed"))?;
            outcome
                .await
                .map_err(|_| anyhow::anyhow!("the command's input is closed"))?
                // One line: the control protocol reports only the top error.
                .map_err(|error| anyhow::anyhow!("writing to the command's input: {error}"))
        })
        .await;
        match result {
            Ok(result) => result,
            Err(_) => {
                cancelled.store(true, Ordering::SeqCst);
                anyhow::bail!(
                    "timed out after {:.1}s writing to the command's input: it is not \
                     reading its stdin, so the text was not (fully) delivered",
                    timeout.as_secs_f64()
                )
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
    mut writer: Box<dyn Write + Send>,
) -> tokio::sync::mpsc::Sender<InputRequest> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<InputRequest>(INPUT_QUEUE);
    thread::spawn(move || {
        while let Some(request) = rx.blocking_recv() {
            let result = write_input(&mut writer, &request);
            if let Some(reply) = request.reply {
                let _ = reply.send(result);
            }
        }
    });
    tx
}

fn write_input(writer: &mut Box<dyn Write + Send>, request: &InputRequest) -> std::io::Result<()> {
    let cancelled = || {
        request
            .cancelled
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    };
    let mut data = request.bytes.as_slice();
    while !data.is_empty() {
        if cancelled() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        match writer.write(data) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(n) => data = &data[n..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    writer.flush()
}

/// Pump one output stream to the hub + log on its own blocking thread. When
/// the last live reader (`remaining` reaching zero) sees EOF, fire
/// `reader_done` so shutdown can wait for the final bytes.
fn spawn_output_reader(
    mut reader: Box<dyn Read + Send>,
    hub: Arc<OutputHub>,
    screen: Arc<Mutex<vt100::Parser>>,
    activity: Arc<Activity>,
    remaining: Arc<AtomicUsize>,
    reader_done: Arc<tokio::sync::Notify>,
    translate_newlines: bool,
) {
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    activity.last_ms.store(now_ms(), Ordering::Relaxed);
                    match screen.lock() {
                        Ok(mut p) => {
                            if translate_newlines {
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
        assert_eq!(client.recv().await.unwrap(), b"still captured");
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
        let live = resumed.output.recv().await.unwrap();
        assert_eq!(live.offset, 3);
        assert_eq!(live.data, b"de");

        let fresh = hub.subscribe_resumable(None).unwrap();
        let backlog = fresh.backlog.unwrap();
        assert_eq!(backlog.offset, 0);
        assert_eq!(backlog.data, b"abcde");
        assert!(hub.subscribe_resumable(Some(6)).is_err());
        let _ = std::fs::remove_file(path.with_extension("timestamps.jsonl"));
        let _ = std::fs::remove_file(path);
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
                (error.to_string(), started.elapsed())
            });
            let _ = done_tx.send(result);
        });
        let (error, elapsed) = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("a blocked input write stalled the runtime");
        assert!(error.contains("timed out"), "{error}");
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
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
            let bytes = tokio::time::timeout(Duration::from_secs(5), output.recv())
                .await
                .unwrap()
                .unwrap();
            seen.extend_from_slice(&bytes);
        }
        assert_eq!(seen, b"ab\n");
        kill_pane(&pane);
    }

    /// Pipe output renders lines at column 0 in the live screen, and the
    /// screenshot's `screen_seq` counts the chunks it shows.
    #[test]
    fn pipe_output_screenshot_has_no_staircase() {
        let pane = pipe_pane("printf 'a\\nb\\nc\\n'");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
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
            thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// macOS reports EPERM for a process group whose members are all zombies.
    /// That is not a failed signal: the group is gone once they are reaped.
    #[cfg(unix)]
    #[test]
    fn a_group_of_zombies_is_not_a_signalling_error() {
        use nix::sys::signal::Signal;
        use std::os::unix::process::CommandExt;
        use std::time::Duration;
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
