//! The exec protocol: the exec client (the babysit process that runs
//! `--host ts://<name>`, through the local serve's relay) asks a remote
//! `babysit serve` (server) to run `babysit <args>` and relays stdio, exit
//! code, and connection loss with ssh-like semantics.
//!
//! Flow control: every queue between a producer (the remote command's
//! output, the local stdin, the client's input for the remote command) and
//! the connection is bounded, so a slow consumer stops the producer instead
//! of letting either side buffer a whole stream. Liveness is kept apart from
//! consumption: each side's writer sends `PING` frames by itself, and a side
//! does not count the time it spends waiting for its own local consumer as
//! silence from the peer. With stdin credit (see `frame`), the server holds
//! the client's input back with a window instead of by not reading, so it
//! keeps reading the connection (and its keepalives) while the remote
//! command does not read its stdin.

use super::AbortOnDrop;
use super::compress::{self, Compressor, Decompressor};
use super::frame::{
    self, ERROR, EXIT, ExecHeader, Frame, PING, PROTOCOL_VERSION, STDERR, STDERR_ZSTD, STDIN,
    STDIN_EOF, STDOUT, STDOUT_ZSTD,
};
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, MissedTickBehavior};

/// Read buffer for the exec stream (see `serve`).
const READ_BUFFER: usize = 64 * 1024;

/// Frames queued between a producer and the writer, or between the reader
/// and its consumer. Output frames carry at most 32 KiB of output each.
const QUEUE_FRAMES: usize = 32;

/// `STDIN` payloads queued for the remote command's stdin.
const STDIN_QUEUE: usize = 16;

/// The stdin window a server grants a client that asked for stdin credit:
/// how much of the client's input it holds while the remote command does not
/// take it. One round trip moves at most this much input.
const STDIN_WINDOW: u32 = 1 << 20;

/// Without stdin credit (a client that predates it), the server holds the
/// client's input back by not reading the connection while the remote
/// command does not take its stdin, so it cannot see the client's keepalive
/// either. It then waits this many keepalive timeouts before it treats the
/// client as gone.
const STDIN_STALL_TIMEOUTS: u32 = 6;

/// Variables of serve's own environment that are not passed to the commands
/// it runs: the tailnet login key and control server (`TS_AUTHKEY`,
/// `TS_CONTROL_URL`), serve's tracing filter (`BABYSIT_SERVE_TRACE`), and the
/// lock descriptor serve hands to its restarted image
/// (`BABYSIT_SERVE_LOCK_FD`). serve keeps them for itself (a restart
/// re-executes it with the same environment).
pub(crate) const SERVE_ONLY_ENV: &[&str] = &[
    "TS_AUTHKEY",
    "TS_CONTROL_URL",
    "BABYSIT_SERVE_TRACE",
    "BABYSIT_SERVE_LOCK_FD",
];

/// How long [`refuse`] may take to deliver its error.
const REFUSE_TIMEOUT: Duration = Duration::from_secs(10);

/// Exit code for any transport failure, like ssh's (one constant for every
/// remote path).
pub use crate::remote::TRANSPORT_FAILURE;

/// Keepalive timing: a ping every 3 seconds, and a peer silent for 10
/// seconds is gone (about what ssh's ServerAliveInterval=3 and
/// ServerAliveCountMax=2 give), so a remote attach notices a lost network
/// within roughly 10 seconds.
#[derive(Debug, Clone, Copy)]
pub struct Keepalive {
    pub interval: Duration,
    pub timeout: Duration,
}

impl Default for Keepalive {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(3),
            timeout: Duration::from_secs(10),
        }
    }
}

/// Spawn a task that reads frames into a bounded channel (cancel-safe
/// consumption from `select!`). The channel ends after the stream ends; a
/// read error (a broken connection or a protocol violation such as an
/// oversized frame) is delivered as the last item. Dropping the returned
/// guard stops the task and drops the reader, so a peer that never sends
/// EOF cannot keep the connection alive.
fn spawn_frame_reader<R>(mut reader: R) -> (mpsc::Receiver<Result<Frame>>, AbortOnDrop)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::channel(QUEUE_FRAMES);
    let task = tokio::spawn(async move {
        loop {
            match frame::read_frame(&mut reader).await {
                Ok(Some(frame)) => {
                    if tx.send(Ok(frame)).await.is_err() {
                        return;
                    }
                }
                Ok(None) => return,
                Err(error) => {
                    let _ = tx.send(Err(error)).await;
                    return;
                }
            }
        }
    });
    (rx, AbortOnDrop(task))
}

/// Spawn the single owner of the write half. It writes the queued frames and,
/// every `ping` interval, a `PING`, so keepalives never wait behind a queue
/// of output or input. `first`, when given, is written before anything else.
/// Dropping every sender flushes the queue and shuts the writer down;
/// dropping the guard stops it at once.
fn spawn_frame_writer<W>(
    mut writer: W,
    ping: Duration,
    first: Option<Frame>,
) -> (mpsc::Sender<Frame>, AbortOnDrop)
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel::<Frame>(QUEUE_FRAMES);
    let task = tokio::spawn(async move {
        if let Some(frame) = first
            && frame::write_frame(&mut writer, &frame).await.is_err()
        {
            return;
        }
        let mut ticker = tokio::time::interval(ping);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let frame = tokio::select! {
                frame = rx.recv() => match frame {
                    Some(frame) => frame,
                    None => break,
                },
                _ = ticker.tick() => Frame::new(PING, Vec::new()),
            };
            if frame::write_frame(&mut writer, &frame).await.is_err() {
                return;
            }
        }
        let _ = writer.shutdown().await;
    });
    (tx, AbortOnDrop(task))
}

/// Forward a byte stream as frames of `kind`, each read as one frame (so
/// nothing waits for a buffer to fill). With a compressor, every read is
/// compressed and flushed into its own frame. Waits while the queue is full,
/// so the source is read only as fast as the connection carries it.
async fn pump<R: AsyncRead + Unpin>(
    mut reader: R,
    kind: u8,
    mut compressor: Option<Compressor>,
    tx: mpsc::Sender<Frame>,
) {
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        let n = match reader.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        let payload = match &mut compressor {
            None => buf[..n].to_vec(),
            Some(compressor) => match compressor.compress(&buf[..n]) {
                Ok(packed) => packed,
                Err(error) => {
                    let message = format!("compressing output: {error}");
                    let _ = tx.send(Frame::new(ERROR, message)).await;
                    return;
                }
            },
        };
        if tx.send(Frame::new(kind, payload)).await.is_err() {
            return;
        }
    }
}

/// The frame kind and compressor for one output stream: zstd when the client
/// listed it (and a compressor could be made), plain `kind` otherwise.
fn output_encoding(header: &ExecHeader, plain: u8, zstd: u8) -> (u8, Option<Compressor>) {
    if header.compress.iter().any(|name| name == compress::ZSTD)
        && let Ok(compressor) = Compressor::new()
    {
        return (zstd, Some(compressor));
    }
    (plain, None)
}

/// Send an ERROR frame and close, for requests refused before running
/// anything. Gives up after a few seconds, so a peer that stops reading
/// cannot hold the connection.
pub async fn refuse<S>(stream: S, message: &str)
where
    S: AsyncWrite + Unpin,
{
    refuse_within(stream, message, REFUSE_TIMEOUT).await;
}

async fn refuse_within<S>(mut stream: S, message: &str, limit: Duration)
where
    S: AsyncWrite + Unpin,
{
    let _ = tokio::time::timeout(limit, async {
        let _ =
            frame::write_frame(&mut stream, &Frame::new(ERROR, message.as_bytes().to_vec())).await;
        let _ = stream.shutdown().await;
    })
    .await;
}

/// Queue an ERROR frame, close the queue, and wait (at most `limit`) for the
/// writer to deliver it.
async fn send_error(
    out: mpsc::Sender<Frame>,
    mut writer: AbortOnDrop,
    message: &str,
    limit: Duration,
) {
    let _ = tokio::time::timeout(limit, async {
        let _ = out
            .send(Frame::new(ERROR, message.as_bytes().to_vec()))
            .await;
        drop(out);
        let _ = (&mut writer.0).await;
    })
    .await;
}

/// Wait for room in a queue that may already be closed (`None` never
/// resolves).
async fn reserve<T>(tx: Option<mpsc::Sender<T>>) -> Option<mpsc::OwnedPermit<T>> {
    match tx {
        Some(tx) => tx.reserve_owned().await.ok(),
        None => std::future::pending().await,
    }
}

/// The user's home directory, when it is one.
fn home_dir() -> Option<std::path::PathBuf> {
    directories::BaseDirs::new()
        .map(|base| base.home_dir().to_path_buf())
        .filter(|home| home.is_dir())
}

/// The remote command for `header`: `<exe> <args>` in its own process group,
/// with the client's `TERM`, in the home directory, and without the
/// variables that belong to serve itself.
fn remote_command(exe: &Path, header: &ExecHeader) -> Command {
    let mut command = Command::new(exe);
    command
        .args(&header.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(false)
        // The client forwards the session it runs in (`--parent`) and its
        // namespace itself; the server's own (it may run inside a babysit
        // session) must not leak into the request.
        .env_remove("BABYSIT_SESSION_ID")
        .env_remove("BABYSIT_NAMESPACE");
    for name in SERVE_ONLY_ENV {
        command.env_remove(name);
    }
    match header.term.as_deref().filter(|term| !term.is_empty()) {
        Some(term) => command.env("TERM", term),
        None => command.env_remove("TERM"),
    };
    // Start in the home directory, as sshd does. A service manager starts
    // serve in `/` (launchd always), and a command run without `--cwd`
    // (`babysit run` starts there) would inherit it.
    if let Some(home) = home_dir() {
        command.current_dir(&home).env("PWD", &home);
    }
    command
}

/// The server's account of a credit client's stdin window: every byte the
/// client sent is in exactly one of `pending`, `in_flight` and `owed` until
/// it is granted back, so their sum is what the client has used of
/// [`STDIN_WINDOW`].
struct StdinCredit {
    /// Received, waiting for room in the stdin queue.
    pending: Vec<u8>,
    /// Handed to the stdin writer, not yet reported written.
    in_flight: usize,
    /// Written to the command (or dropped because its stdin is closed), not
    /// yet granted back.
    owed: usize,
    /// `STDIN_EOF` arrived while `pending` still held input: close the
    /// command's stdin once that is queued.
    eof: bool,
    /// Byte counts the stdin writer has written; closed when it stops.
    written: mpsc::UnboundedReceiver<usize>,
    writer_running: bool,
}

impl StdinCredit {
    fn used(&self) -> usize {
        self.pending.len() + self.in_flight + self.owed
    }

    /// Input that will never reach the command: grant it back.
    fn drop_pending(&mut self) {
        self.owed += self.pending.len();
        self.pending = Vec::new();
    }
}

/// Server side: read the header, run `<exe> <args>`, relay until it exits or
/// the connection is lost (then the process group gets SIGHUP, and SIGKILL
/// two seconds later, like sshd).
pub async fn serve<S>(stream: S, exe: &Path, keepalive: Keepalive) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (read_half, write_half) = tokio::io::split(stream);
    // Every read on a netstack stream is a round trip to its actor: read the
    // header line and the frames after it through one buffer.
    let mut read_half = BufReader::with_capacity(READ_BUFFER, read_half);
    let header = tokio::time::timeout(keepalive.timeout, frame::read_line(&mut read_half))
        .await
        .context("timed out waiting for the exec header")??
        .context("connection closed before the exec header")?;
    let header = match serde_json::from_str::<ExecHeader>(&header) {
        Ok(header) if header.version != PROTOCOL_VERSION => Err(format!(
            "remote babysit speaks tailnet protocol {PROTOCOL_VERSION}, client sent {}; upgrade babysit on both hosts",
            header.version
        )),
        Ok(header) => Ok(header),
        Err(error) => Err(format!("invalid exec header: {error}")),
    };
    // A credit client learns that this server grants credit from its very
    // first frame (see `frame`).
    let first = match &header {
        Ok(header) if header.stdin_credit => Some(Frame::stdin_credit(STDIN_WINDOW)),
        _ => None,
    };
    let (out, mut writer) = spawn_frame_writer(write_half, keepalive.interval, first);
    let header = match header {
        Ok(header) => header,
        Err(message) => {
            send_error(out, writer, &message, keepalive.timeout).await;
            bail!(message);
        }
    };

    let mut child = match remote_command(exe, &header).spawn() {
        Ok(child) => child,
        Err(error) => {
            let message = format!("starting remote babysit: {error}");
            send_error(out, writer, &message, keepalive.timeout).await;
            return Err(error).context("starting remote babysit");
        }
    };
    let pgid = child.id().map(|pid| nix::unistd::Pid::from_raw(pid as i32));
    let mut registered = pgid.map(|pgid| RUNNING.register(pgid));

    let (stdout_kind, stdout_compressor) = output_encoding(&header, STDOUT, STDOUT_ZSTD);
    let (stderr_kind, stderr_compressor) = output_encoding(&header, STDERR, STDERR_ZSTD);
    let stdout = tokio::spawn(pump(
        child.stdout.take().unwrap(),
        stdout_kind,
        stdout_compressor,
        out.clone(),
    ));
    let stderr = tokio::spawn(pump(
        child.stderr.take().unwrap(),
        stderr_kind,
        stderr_compressor,
        out.clone(),
    ));
    let (stdin_tx, mut stdin_rx) = mpsc::channel::<Vec<u8>>(STDIN_QUEUE);
    let (written_tx, written_rx) = mpsc::unbounded_channel::<usize>();
    let mut credit = header.stdin_credit.then(|| StdinCredit {
        pending: Vec::new(),
        in_flight: 0,
        owed: 0,
        eof: false,
        written: written_rx,
        writer_running: true,
    });
    let written_tx = credit.is_some().then_some(written_tx);
    let mut child_stdin = child.stdin.take().unwrap();
    tokio::spawn(async move {
        while let Some(bytes) = stdin_rx.recv().await {
            if child_stdin.write_all(&bytes).await.is_err() {
                return;
            }
            if let Some(written) = &written_tx {
                let _ = written.send(bytes.len());
            }
        }
        // Sender dropped (STDIN_EOF or connection end): close the pipe.
    });
    let mut stdin_tx = Some(stdin_tx);
    // Without credit: a STDIN payload waiting for room in the stdin queue.
    // While one waits, the connection is not read: that is the backpressure
    // on the client.
    let mut stdin_pending: Option<Vec<u8>> = None;

    let done = async move {
        let status = child.wait().await;
        let _ = stdout.await;
        let _ = stderr.await;
        status
    };
    tokio::pin!(done);

    let (mut incoming, _reader) = spawn_frame_reader(read_half);
    let mut ticker = tokio::time::interval(keepalive.interval);
    let mut last_seen = Instant::now();
    let mut out = Some(out);
    // The command has exited: its EXIT frame waits for room in the queue,
    // then the writer drains the queue while the client stays alive.
    let mut exited = false;
    let mut exit: Option<Frame> = None;
    loop {
        let credit_pending = credit.as_ref().is_some_and(|c| !c.pending.is_empty());
        let credit_writer = credit.as_ref().is_some_and(|c| c.writer_running);
        let credit_owed = credit.as_ref().is_some_and(|c| c.owed > 0);
        tokio::select! {
            status = &mut done, if !exited => {
                exited = true;
                let code = match status {
                    Ok(status) => exit_code(status),
                    Err(_) => TRANSPORT_FAILURE,
                };
                exit = Some(Frame::exit(code));
                stdin_tx = None;
                stdin_pending = None;
                // Nothing more is delivered, so nothing more is granted.
                credit = None;
                registered = None;
            }
            permit = reserve(out.clone()), if exit.is_some() => {
                if let (Some(permit), Some(frame)) = (permit, exit.take()) {
                    permit.send(frame);
                }
                exit = None;
                // Closing the queue lets the writer finish and shut down.
                out = None;
            }
            _ = &mut writer.0, if exited && out.is_none() => return Ok(()),
            permit = reserve(stdin_tx.clone()), if stdin_pending.is_some() => {
                match (permit, stdin_pending.take()) {
                    (Some(permit), Some(bytes)) => {
                        permit.send(bytes);
                    }
                    // The command closed its stdin: drop the input.
                    _ => stdin_tx = None,
                }
                // The wait was on the command, not the client.
                last_seen = Instant::now();
            }
            permit = reserve(stdin_tx.clone()), if credit_pending => {
                let credit = credit.as_mut().expect("credit_pending implies credit");
                match permit {
                    Some(permit) => {
                        let bytes = std::mem::take(&mut credit.pending);
                        credit.in_flight += bytes.len();
                        permit.send(bytes);
                        if credit.eof {
                            stdin_tx = None;
                        }
                    }
                    None => {
                        credit.drop_pending();
                        stdin_tx = None;
                    }
                }
            }
            written = async {
                match credit.as_mut() {
                    Some(credit) => credit.written.recv().await,
                    None => std::future::pending().await,
                }
            }, if credit_writer => {
                let credit = credit.as_mut().expect("credit_writer implies credit");
                match written {
                    Some(bytes) => {
                        credit.in_flight -= bytes;
                        credit.owed += bytes;
                    }
                    // The writer stopped (the command closed its stdin, or
                    // the pipe was closed after STDIN_EOF): what it held and
                    // what waits for it never reaches the command.
                    None => {
                        credit.writer_running = false;
                        credit.owed += std::mem::take(&mut credit.in_flight);
                        credit.drop_pending();
                        stdin_tx = None;
                    }
                }
            }
            permit = reserve(out.clone()), if credit_owed && !exited => {
                if let (Some(permit), Some(credit)) = (permit, credit.as_mut()) {
                    let grant = std::mem::take(&mut credit.owed);
                    // At most STDIN_WINDOW, which fits.
                    permit.send(Frame::stdin_credit(grant as u32));
                }
            }
            frame = incoming.recv(), if stdin_pending.is_none() => match frame {
                Some(Ok(frame)) => {
                    last_seen = Instant::now();
                    match (frame.kind, credit.as_mut()) {
                        (STDIN, Some(credit)) => {
                            let len = frame.payload.len();
                            if credit.used() + len > STDIN_WINDOW as usize {
                                hang_up(registered.take());
                                bail!("the client sent more stdin than its window allows");
                            }
                            match &stdin_tx {
                                Some(tx) if !credit.eof => {
                                    if credit.pending.is_empty() {
                                        match tx.try_send(frame.payload) {
                                            Ok(()) => credit.in_flight += len,
                                            Err(mpsc::error::TrySendError::Full(bytes)) => {
                                                credit.pending = bytes;
                                            }
                                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                                credit.owed += len;
                                                stdin_tx = None;
                                            }
                                        }
                                    } else {
                                        credit.pending.extend_from_slice(&frame.payload);
                                    }
                                }
                                // Input after the end of input, or for a
                                // command that closed its stdin.
                                _ => credit.owed += len,
                            }
                        }
                        (STDIN_EOF, Some(credit)) => {
                            if credit.pending.is_empty() {
                                stdin_tx = None;
                            } else {
                                credit.eof = true;
                            }
                        }
                        (STDIN, None) => {
                            if let Some(tx) = &stdin_tx {
                                match tx.try_send(frame.payload) {
                                    Ok(()) => {}
                                    Err(mpsc::error::TrySendError::Full(bytes)) => {
                                        stdin_pending = Some(bytes);
                                    }
                                    Err(mpsc::error::TrySendError::Closed(_)) => stdin_tx = None,
                                }
                            }
                        }
                        (STDIN_EOF, None) => stdin_tx = None,
                        _ => {}
                    }
                }
                // After the exit, the client may close as soon as it has
                // the EXIT frame: nothing is left to deliver then.
                _ if exited => return Ok(()),
                Some(Err(error)) => {
                    hang_up(registered.take());
                    return Err(error.context("reading from the client"));
                }
                None => {
                    hang_up(registered.take());
                    bail!("client disconnected before the command exited");
                }
            },
            _ = ticker.tick() => {
                let limit = if stdin_pending.is_some() {
                    keepalive.timeout * STDIN_STALL_TIMEOUTS
                } else {
                    keepalive.timeout
                };
                if last_seen.elapsed() > limit {
                    if exited {
                        bail!("client keepalive timed out after the command exited");
                    }
                    hang_up(registered.take());
                    bail!("client keepalive timed out");
                }
            }
        }
    }
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(TRANSPORT_FAILURE)
}

/// SIGHUP to the command's process group, SIGKILL two seconds later. The
/// group stays registered until then, so a restart in between still ends it.
fn hang_up(registered: Option<Registered<'static>>) {
    use nix::sys::signal::{Signal, killpg};
    let Some(registered) = registered else { return };
    if killpg(registered.pgid, Signal::SIGHUP).is_err() {
        return;
    }
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let _ = killpg(registered.pgid, Signal::SIGKILL);
        drop(registered);
    });
}

/// The process groups of the commands that exec servers in this process are
/// running. serve restarts by exec'ing itself with the same pid, so these
/// commands would stay behind as children nobody supervises (and as zombies
/// once they exit); serve ends them before it restarts.
pub(crate) static RUNNING: ProcessGroups = ProcessGroups::new();

pub(crate) struct ProcessGroups(std::sync::Mutex<Vec<nix::unistd::Pid>>);

impl ProcessGroups {
    pub(crate) const fn new() -> Self {
        Self(std::sync::Mutex::new(Vec::new()))
    }

    /// Track `pgid` until the returned guard is dropped.
    pub(crate) fn register(&self, pgid: nix::unistd::Pid) -> Registered<'_> {
        self.0.lock().unwrap().push(pgid);
        Registered { groups: self, pgid }
    }

    /// Send `signal` to every tracked process group.
    pub(crate) fn signal_all(&self, signal: nix::sys::signal::Signal) {
        for pgid in self.0.lock().unwrap().iter() {
            let _ = nix::sys::signal::killpg(*pgid, signal);
        }
    }

    #[cfg(test)]
    fn contains(&self, pgid: nix::unistd::Pid) -> bool {
        self.0.lock().unwrap().contains(&pgid)
    }
}

pub(crate) struct Registered<'a> {
    groups: &'a ProcessGroups,
    pgid: nix::unistd::Pid,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        let mut groups = self.groups.0.lock().unwrap();
        if let Some(index) = groups.iter().position(|pgid| *pgid == self.pgid) {
            groups.swap_remove(index);
        }
    }
}

/// How much of its stdin a client may send (see `frame` for stdin credit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StdinWindow {
    /// The client asked for credit and has not heard from the server yet.
    Unknown,
    /// No window: the server predates stdin credit (or was not asked), and
    /// holds input back by not reading.
    Unlimited,
    /// The total the server has granted so far.
    Granted(u64),
}

/// Forward the local stdin as `STDIN` frames, within the window. Returns
/// at EOF (or once the connection is gone), and with the error when reading
/// the local stdin fails.
async fn pump_stdin<R: AsyncRead + Unpin>(
    mut reader: R,
    mut window: watch::Receiver<StdinWindow>,
    tx: mpsc::Sender<Frame>,
) -> std::io::Result<()> {
    let mut buf = vec![0u8; 32 * 1024];
    let mut sent: u64 = 0;
    loop {
        let room = loop {
            match *window.borrow_and_update() {
                StdinWindow::Unlimited => break buf.len(),
                StdinWindow::Granted(total) if total > sent => {
                    break buf.len().min((total - sent) as usize);
                }
                _ => {}
            }
            if window.changed().await.is_err() {
                return Ok(());
            }
        };
        let n = reader.read(&mut buf[..room]).await?;
        if n == 0 {
            return Ok(());
        }
        sent += n as u64;
        if tx.send(Frame::new(STDIN, buf[..n].to_vec())).await.is_err() {
            return Ok(());
        }
    }
}

/// Client side: send the header, relay stdio, and return the remote exit code
/// (or [`TRANSPORT_FAILURE`] when the connection fails or the server refuses).
/// With no `stdin`, the remote stdin is closed at once (like `ssh -n`).
///
/// When reading `stdin` fails, the remote command must not take what it got
/// for all of its input: the connection is dropped without `STDIN_EOF` (the
/// server then hangs up the command), and the result is
/// [`TRANSPORT_FAILURE`], as nothing tells how far the command got. An
/// `EXIT` that had already arrived when the read failed wins, with its code.
pub async fn client<S, I, O, E>(
    stream: S,
    header: &ExecHeader,
    stdin: Option<I>,
    stdout: O,
    mut stderr: E,
    keepalive: Keepalive,
) -> i32
where
    S: AsyncRead + AsyncWrite + Send + 'static,
    I: AsyncRead + Unpin + Send + 'static,
    O: AsyncWrite + Unpin,
    E: AsyncWrite + Unpin,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    if let Err(error) = frame::write_line(&mut write_half, header).await {
        report(&mut stderr, &format!("sending request: {error}")).await;
        return TRANSPORT_FAILURE;
    }
    // `out` lives until this returns: closing the queue would shut the
    // connection's write half, which the server takes for a disconnect.
    let (out, _writer) = spawn_frame_writer(write_half, keepalive.interval, None);
    let (window_tx, window_rx) = watch::channel(if header.stdin_credit {
        StdinWindow::Unknown
    } else {
        StdinWindow::Unlimited
    });
    let (stdin_failed_tx, mut stdin_failed) = mpsc::channel::<std::io::Error>(1);
    let mut stdin_watched = stdin.is_some();
    let _stdin_pump = match stdin {
        Some(stdin) => {
            let stdin_out = out.clone();
            Some(AbortOnDrop(tokio::spawn(async move {
                match pump_stdin(stdin, window_rx, stdin_out.clone()).await {
                    Ok(()) => {
                        let _ = stdin_out.send(Frame::new(STDIN_EOF, Vec::new())).await;
                    }
                    Err(error) => {
                        let _ = stdin_failed_tx.send(error).await;
                    }
                }
            })))
        }
        None => {
            drop((window_rx, stdin_failed_tx));
            let _ = out.send(Frame::new(STDIN_EOF, Vec::new())).await;
            None
        }
    };

    let (mut incoming, _reader) =
        spawn_frame_reader(BufReader::with_capacity(READ_BUFFER, read_half));
    let mut ticker = tokio::time::interval(keepalive.interval);
    let mut last_seen = Instant::now();
    let mut output = Output {
        stdout,
        stderr,
        stdout_zstd: None,
        stderr_zstd: None,
    };
    loop {
        tokio::select! {
            biased;
            // While the command still runs, a failed local read ends the
            // connection with no `STDIN_EOF`, so it never sees a clean end of
            // input. The frames already received are relayed first, and an
            // `EXIT` among them wins (the command may have stopped reading
            // early). Only those: a busy stream does not delay the failure.
            failed = stdin_failed.recv(), if stdin_watched => match failed {
                Some(error) => {
                    for _ in 0..incoming.len() {
                        let Ok(Ok(frame)) = incoming.try_recv() else {
                            break;
                        };
                        if let Some(code) = output.relay(&frame).await {
                            return code;
                        }
                    }
                    let message = format!(
                        "reading local stdin failed: {error}; ending the connection without an end of input"
                    );
                    report(&mut output.stderr, &message).await;
                    return TRANSPORT_FAILURE;
                }
                None => stdin_watched = false,
            },
            // Frames already received go before the deadline below: it is
            // about the server going quiet, not about frames waiting here.
            frame = incoming.recv() => {
                let frame = match frame {
                    Some(Ok(frame)) => frame,
                    Some(Err(error)) => {
                        let message = format!("connection to the remote babysit failed: {error:#}");
                        report(&mut output.stderr, &message).await;
                        return TRANSPORT_FAILURE;
                    }
                    None => {
                        report(&mut output.stderr, "connection to the remote babysit was lost").await;
                        return TRANSPORT_FAILURE;
                    }
                };
                // The server's first frame tells whether it grants stdin
                // credit (see `frame`).
                window_tx.send_if_modified(|window| match (*window, frame.credit()) {
                    (StdinWindow::Unknown, Some(bytes)) => {
                        *window = StdinWindow::Granted(u64::from(bytes));
                        true
                    }
                    (StdinWindow::Unknown, None) => {
                        *window = StdinWindow::Unlimited;
                        true
                    }
                    (StdinWindow::Granted(total), Some(bytes)) => {
                        *window = StdinWindow::Granted(total + u64::from(bytes));
                        true
                    }
                    _ => false,
                });
                if let Some(code) = output.relay(&frame).await {
                    return code;
                }
                // A slow local reader may have held the write above for a
                // long time. The server kept running (our writer kept
                // pinging it) and its frames were only waiting to be read,
                // so that time is not silence.
                last_seen = Instant::now();
            }
            _ = ticker.tick() => {
                if last_seen.elapsed() > keepalive.timeout {
                    report(&mut output.stderr, "remote babysit stopped responding").await;
                    return TRANSPORT_FAILURE;
                }
            }
        }
    }
}

/// Where the client writes the remote command's output.
struct Output<O, E> {
    stdout: O,
    stderr: E,
    // One zstd stream per output, started by its first compressed frame.
    stdout_zstd: Option<Decompressor>,
    stderr_zstd: Option<Decompressor>,
}

impl<O: AsyncWrite + Unpin, E: AsyncWrite + Unpin> Output<O, E> {
    /// Writes out one frame from the server. Returns the client's exit code
    /// when the frame ends the exchange (`EXIT`, `ERROR`, or output that
    /// cannot be written or decoded).
    async fn relay(&mut self, frame: &Frame) -> Option<i32> {
        match frame.kind {
            STDOUT => {
                if self.stdout.write_all(&frame.payload).await.is_err() {
                    return Some(TRANSPORT_FAILURE);
                }
                let _ = self.stdout.flush().await;
            }
            STDERR => {
                let _ = self.stderr.write_all(&frame.payload).await;
                let _ = self.stderr.flush().await;
            }
            STDOUT_ZSTD => {
                let bytes = match decompress(&mut self.stdout_zstd, &frame.payload) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        let message = format!("corrupt compressed stdout: {error}");
                        report(&mut self.stderr, &message).await;
                        return Some(TRANSPORT_FAILURE);
                    }
                };
                if self.stdout.write_all(&bytes).await.is_err() {
                    return Some(TRANSPORT_FAILURE);
                }
                let _ = self.stdout.flush().await;
            }
            STDERR_ZSTD => {
                let bytes = match decompress(&mut self.stderr_zstd, &frame.payload) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        let message = format!("corrupt compressed stderr: {error}");
                        report(&mut self.stderr, &message).await;
                        return Some(TRANSPORT_FAILURE);
                    }
                };
                let _ = self.stderr.write_all(&bytes).await;
                let _ = self.stderr.flush().await;
            }
            EXIT => return Some(frame.exit_code().unwrap_or(TRANSPORT_FAILURE)),
            ERROR => {
                report(&mut self.stderr, &String::from_utf8_lossy(&frame.payload)).await;
                return Some(TRANSPORT_FAILURE);
            }
            _ => {}
        }
        None
    }
}

fn decompress(stream: &mut Option<Decompressor>, payload: &[u8]) -> std::io::Result<Vec<u8>> {
    let decompressor = match stream {
        Some(decompressor) => decompressor,
        None => stream.insert(Decompressor::new()?),
    };
    decompressor.decompress(payload)
}

async fn report<E: AsyncWrite + Unpin>(stderr: &mut E, message: &str) {
    let _ = stderr
        .write_all(format!("babysit: tailnet: {message}\n").as_bytes())
        .await;
    let _ = stderr.flush().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use std::path::PathBuf;
    use tokio::net::UnixStream;

    /// A current client's header: asks for zstd and stdin credit.
    fn header(script: &str) -> ExecHeader {
        ExecHeader {
            version: PROTOCOL_VERSION,
            args: vec!["-c".into(), script.into()],
            term: Some("xterm-test".into()),
            compress: vec![compress::ZSTD.into()],
            stdin_credit: true,
        }
    }

    /// A header without compression or stdin credit (what clients before
    /// 0.24 send).
    fn plain_header(script: &str) -> ExecHeader {
        ExecHeader {
            compress: Vec::new(),
            stdin_credit: false,
            ..header(script)
        }
    }

    /// A 0.24 to 0.49 client's header: zstd, no stdin credit.
    fn uncredited_header(script: &str) -> ExecHeader {
        ExecHeader {
            stdin_credit: false,
            ..header(script)
        }
    }

    async fn run(script: &str, stdin: &'static [u8]) -> (i32, Vec<u8>, Vec<u8>) {
        run_with(&header(script), stdin).await
    }

    async fn run_with(header: &ExecHeader, stdin: &'static [u8]) -> (i32, Vec<u8>, Vec<u8>) {
        run_input(header, Some(stdin)).await
    }

    async fn run_input(
        header: &ExecHeader,
        stdin: Option<&'static [u8]>,
    ) -> (i32, Vec<u8>, Vec<u8>) {
        let (server, client_end) = UnixStream::pair().unwrap();
        let server = tokio::spawn(async move {
            serve(server, &PathBuf::from("/bin/sh"), Keepalive::default()).await
        });
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = client(
            client_end,
            header,
            stdin,
            &mut out,
            &mut err,
            Keepalive::default(),
        )
        .await;
        server.await.unwrap().unwrap();
        (code, out, err)
    }

    #[tokio::test]
    async fn relays_stdio_term_and_exit_code() {
        let script = "cat; echo \"$TERM\"; echo oops >&2; exit 7";
        for header in [header(script), plain_header(script)] {
            let (code, out, err) = run_with(&header, b"in\n").await;
            assert_eq!(code, 7);
            assert_eq!(out, b"in\nxterm-test\n");
            assert_eq!(err, b"oops\n");
        }
    }

    /// The remote command starts in the home directory, as over SSH, not in
    /// serve's own working directory (`/` under launchd).
    #[tokio::test]
    async fn runs_in_the_home_directory() {
        let home = home_dir().expect("no home directory");
        let (code, out, err) = run_with(&header("pwd -P; echo \"$PWD\""), b"").await;
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        let expected = format!(
            "{}\n{}\n",
            home.canonicalize().unwrap().display(),
            home.display()
        );
        assert_eq!(String::from_utf8_lossy(&out), expected);
    }

    /// Without stdin the remote command reads EOF at once, as with `ssh -n`.
    #[tokio::test]
    async fn no_stdin_closes_the_remote_stdin_at_once() {
        let header = header("cat; echo done");
        let (code, out, err) =
            tokio::time::timeout(Duration::from_secs(10), run_input(&header, None))
                .await
                .expect("the remote command never saw stdin EOF");
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert_eq!(out, b"done\n");
    }

    /// Mixed compressible text and noise, so both zstd paths are exercised.
    fn mixed_bytes(len: usize) -> Vec<u8> {
        let mut state = 0x2545f4914f6cdd1du64;
        let mut data = Vec::with_capacity(len);
        let mut line = 0u64;
        while data.len() < len {
            line += 1;
            if line.is_multiple_of(7) {
                for _ in 0..4096 {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    data.push(state as u8);
                }
            } else {
                data.extend_from_slice(
                    format!("{{\"id\":\"{line:06}\",\"status\":\"running\"}}\n").as_bytes(),
                );
            }
        }
        data.truncate(len);
        data
    }

    #[tokio::test]
    async fn large_and_small_outputs_round_trip_either_way() {
        let dir = tempfile_dir();
        for len in [0, 1, 5, 32 * 1024 + 1, 3 << 20] {
            let data = mixed_bytes(len);
            let path = dir.join(format!("data-{len}"));
            std::fs::write(&path, &data).unwrap();
            let script = format!("cat '{0}'; cat '{0}' >&2; exit 3", path.display());
            for header in [header(&script), plain_header(&script)] {
                let (code, out, err) = run_with(&header, b"").await;
                assert_eq!(code, 3, "len {len}");
                assert!(out == data, "stdout differs for len {len}");
                assert!(err == data, "stderr differs for len {len}");
            }
        }
    }

    /// Frames the server sends for `header`, read by a hand-rolled client that
    /// writes `header_line` verbatim (as an older client would).
    async fn server_frames(header_line: &str) -> Vec<Frame> {
        let (server, mut client_end) = UnixStream::pair().unwrap();
        let server = tokio::spawn(async move {
            serve(server, &PathBuf::from("/bin/sh"), Keepalive::default()).await
        });
        client_end
            .write_all(format!("{header_line}\n").as_bytes())
            .await
            .unwrap();
        let mut frames = Vec::new();
        while let Some(frame) = frame::read_frame(&mut client_end).await.unwrap() {
            let last = frame.kind == EXIT;
            frames.push(frame);
            if last {
                break;
            }
        }
        server.await.unwrap().unwrap();
        frames
    }

    const SCRIPT: &str =
        "i=0; while [ $i -lt 2000 ]; do echo line $i; echo warn $i >&2; i=$((i+1)); done; exit 4";

    fn expected(prefix: &str) -> Vec<u8> {
        (0..2000)
            .flat_map(|i| format!("{prefix} {i}\n").into_bytes())
            .collect()
    }

    #[tokio::test]
    async fn an_old_client_gets_only_the_old_frame_types() {
        // Exactly what 0.23 clients send: no `compress` field.
        let line = serde_json::json!({
            "version": 1,
            "args": ["-c", SCRIPT],
            "term": null,
        })
        .to_string();
        let frames = server_frames(&line).await;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        for frame in &frames {
            match frame.kind {
                STDOUT => out.extend_from_slice(&frame.payload),
                STDERR => err.extend_from_slice(&frame.payload),
                PING | EXIT => {}
                other => panic!("old client got frame type {other}"),
            }
        }
        assert_eq!(frames.last().unwrap().exit_code(), Some(4));
        assert_eq!(out, expected("line"));
        assert_eq!(err, expected("warn"));
    }

    #[tokio::test]
    async fn a_client_that_asks_gets_compressed_output() {
        let line = serde_json::to_string(&uncredited_header(SCRIPT)).unwrap();
        let frames = server_frames(&line).await;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let (mut out_zstd, mut err_zstd) = (None, None);
        for frame in &frames {
            match frame.kind {
                STDOUT_ZSTD => out.extend(decompress(&mut out_zstd, &frame.payload).unwrap()),
                STDERR_ZSTD => err.extend(decompress(&mut err_zstd, &frame.payload).unwrap()),
                PING | EXIT => {}
                other => panic!("unexpected frame type {other}"),
            }
        }
        assert_eq!(frames.last().unwrap().exit_code(), Some(4));
        assert_eq!(out, expected("line"));
        assert_eq!(err, expected("warn"));
    }

    /// A client that asks for stdin credit gets its window as the very first
    /// frame; one that does not never sees a credit frame.
    #[tokio::test]
    async fn stdin_credit_is_granted_first_and_only_when_asked() {
        let line = serde_json::to_string(&header("echo done")).unwrap();
        let frames = server_frames(&line).await;
        assert_eq!(frames[0], Frame::stdin_credit(STDIN_WINDOW));
        for header in [uncredited_header("echo hi"), plain_header("echo hi")] {
            let frames = server_frames(&serde_json::to_string(&header).unwrap()).await;
            assert!(frames.iter().all(|frame| frame.kind != frame::STDIN_CREDIT));
        }
    }

    #[tokio::test]
    async fn unknown_compression_names_fall_back_to_plain_frames() {
        let mut asked = header("echo hi");
        asked.compress = vec!["brotli".into()];
        let frames = server_frames(&serde_json::to_string(&asked).unwrap()).await;
        assert!(frames.iter().any(|frame| frame.kind == STDOUT));
        assert!(frames.iter().all(|frame| frame.kind != STDOUT_ZSTD));
    }

    /// The exec header of 0.23, which an old server parses the current
    /// client's header into.
    #[derive(Deserialize)]
    struct OldExecHeader {
        version: u32,
        args: Vec<String>,
        #[serde(default)]
        term: Option<String>,
    }

    #[tokio::test]
    async fn a_new_client_works_with_an_old_server() {
        let (mut server_end, client_end) = UnixStream::pair().unwrap();
        let server = tokio::spawn(async move {
            // The 0.23 server: parse the header, answer with plain frames.
            let line = frame::read_line(&mut server_end).await.unwrap().unwrap();
            assert!(line.contains("\"compress\":[\"zstd\"]"), "{line}");
            let old: OldExecHeader = serde_json::from_str(&line).unwrap();
            assert_eq!(old.version, PROTOCOL_VERSION);
            assert_eq!(old.term.as_deref(), Some("xterm-test"));
            let reply = old.args.join(" ");
            for frame in [
                Frame::new(STDOUT, format!("{reply}\n")),
                Frame::new(STDERR, "warn\n"),
                Frame::new(PING, Vec::new()),
                Frame::exit(9),
            ] {
                frame::write_frame(&mut server_end, &frame).await.unwrap();
            }
        });
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = client(
            client_end,
            &header("exit 9"),
            Some(tokio::io::empty()),
            &mut out,
            &mut err,
            Keepalive::default(),
        )
        .await;
        server.await.unwrap();
        assert_eq!(code, 9);
        assert_eq!(out, b"-c exit 9\n");
        assert_eq!(err, b"warn\n");
    }

    #[tokio::test]
    async fn corrupt_compressed_output_is_a_transport_failure() {
        let (mut server_end, client_end) = UnixStream::pair().unwrap();
        tokio::spawn(async move {
            frame::read_line(&mut server_end).await.unwrap().unwrap();
            let garbage = Frame::new(STDOUT_ZSTD, b"definitely not zstd".to_vec());
            frame::write_frame(&mut server_end, &garbage).await.unwrap();
            frame::write_frame(&mut server_end, &Frame::exit(0))
                .await
                .unwrap();
            // Keep the connection open until the client gives up.
            let _ = frame::read_frame(&mut server_end).await;
        });
        let mut err = Vec::new();
        let code = client(
            client_end,
            &header("exit 0"),
            Some(tokio::io::empty()),
            Vec::new(),
            &mut err,
            Keepalive::default(),
        )
        .await;
        assert_eq!(code, TRANSPORT_FAILURE);
        assert!(String::from_utf8_lossy(&err).contains("corrupt compressed stdout"));
    }

    /// Interactive streams (attach, `log --follow`) must see each line as soon
    /// as the remote command writes it, not when a compression block fills.
    #[tokio::test]
    async fn each_line_arrives_without_waiting() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        for header in [
            header("while read l; do echo \"got $l\"; echo \"err $l\" >&2; done"),
            plain_header("while read l; do echo \"got $l\"; echo \"err $l\" >&2; done"),
        ] {
            let (server, client_end) = UnixStream::pair().unwrap();
            let server = tokio::spawn(async move {
                serve(server, &PathBuf::from("/bin/sh"), Keepalive::default()).await
            });
            let (mut stdin_w, stdin_r) = tokio::io::duplex(1024);
            let (out_w, out_r) = tokio::io::duplex(1024);
            let (err_w, err_r) = tokio::io::duplex(1024);
            let session = tokio::spawn(async move {
                client(
                    client_end,
                    &header,
                    Some(stdin_r),
                    out_w,
                    err_w,
                    Keepalive::default(),
                )
                .await
            });
            let mut out_lines = BufReader::new(out_r).lines();
            let mut err_lines = BufReader::new(err_r).lines();
            for word in ["a", "b", "c"] {
                stdin_w
                    .write_all(format!("{word}\n").as_bytes())
                    .await
                    .unwrap();
                let within = Duration::from_secs(2);
                let line = tokio::time::timeout(within, out_lines.next_line())
                    .await
                    .expect("stdout line was held back")
                    .unwrap();
                assert_eq!(line.as_deref(), Some(format!("got {word}").as_str()));
                let line = tokio::time::timeout(within, err_lines.next_line())
                    .await
                    .expect("stderr line was held back")
                    .unwrap();
                assert_eq!(line.as_deref(), Some(format!("err {word}").as_str()));
            }
            drop(stdin_w);
            assert_eq!(session.await.unwrap(), 0);
            server.await.unwrap().unwrap();
        }
    }

    /// A stream that counts the read calls made on it.
    struct CountingStream {
        inner: UnixStream,
        reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl AsyncRead for CountingStream {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            self.reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for CountingStream {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    /// Reads on a netstack stream are actor round trips: a long header (and
    /// the frames after it) must not cost one read per byte.
    #[tokio::test]
    async fn the_server_reads_the_header_and_frames_through_a_buffer() {
        let (server, client_end) = UnixStream::pair().unwrap();
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = CountingStream {
            inner: server,
            reads: reads.clone(),
        };
        let server = tokio::spawn(async move {
            serve(counted, &PathBuf::from("/bin/sh"), Keepalive::default()).await
        });
        let padding = "x".repeat(20_000);
        let script = format!(": {padding}; cat >/dev/null; echo done");
        let (code, out, _) = {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = client(
                client_end,
                &header(&script),
                Some(&b"input\n"[..]),
                &mut out,
                &mut err,
                Keepalive::default(),
            )
            .await;
            (code, out, err)
        };
        server.await.unwrap().unwrap();
        assert_eq!(code, 0);
        assert_eq!(out, b"done\n");
        let reads = reads.load(std::sync::atomic::Ordering::Relaxed);
        assert!(reads < 100, "{reads} reads for a 20 kB header");
    }

    #[tokio::test]
    async fn signal_deaths_map_to_128_plus_signal() {
        let (code, _, _) = run("kill -TERM $$", b"").await;
        assert_eq!(code, 128 + 15);
    }

    #[tokio::test]
    async fn version_mismatch_is_refused_with_transport_failure() {
        let (server, client_end) = UnixStream::pair().unwrap();
        let server = tokio::spawn(async move {
            serve(server, &PathBuf::from("/bin/sh"), Keepalive::default()).await
        });
        let mut bad = header("exit 0");
        bad.version = 99;
        let mut err = Vec::new();
        let code = client(
            client_end,
            &bad,
            Some(tokio::io::empty()),
            Vec::new(),
            &mut err,
            Keepalive::default(),
        )
        .await;
        assert_eq!(code, TRANSPORT_FAILURE);
        assert!(String::from_utf8_lossy(&err).contains("protocol"));
        assert!(server.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn disconnect_kills_the_remote_command() {
        let dir = tempfile_dir();
        let pidfile = dir.join("pid");
        let (server, mut client_end) = UnixStream::pair().unwrap();
        let server = tokio::spawn(async move {
            serve(server, &PathBuf::from("/bin/sh"), Keepalive::default()).await
        });
        let script = format!("echo $$ > {}; exec sleep 30", pidfile.display());
        frame::write_line(&mut client_end, &header(&script))
            .await
            .unwrap();
        let pid = loop {
            if let Ok(text) = std::fs::read_to_string(&pidfile)
                && let Ok(pid) = text.trim().parse::<i32>()
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        drop(client_end);
        assert!(server.await.unwrap().is_err());
        let pid = nix::unistd::Pid::from_raw(pid);
        for _ in 0..100 {
            if nix::sys::signal::kill(pid, None).is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("remote command survived the disconnect");
    }

    #[tokio::test]
    async fn silent_peer_times_out() {
        let fast = Keepalive {
            interval: Duration::from_millis(50),
            timeout: Duration::from_millis(200),
        };
        // A server that accepts but never answers.
        let (silent, client_end) = UnixStream::pair().unwrap();
        let mut err = Vec::new();
        let code = client(
            client_end,
            &header("exit 0"),
            Some(tokio::io::empty()),
            Vec::new(),
            &mut err,
            fast,
        )
        .await;
        assert_eq!(code, TRANSPORT_FAILURE);
        assert!(String::from_utf8_lossy(&err).contains("stopped responding"));
        drop(silent);
    }

    /// Short keepalives, with room for a loaded test machine.
    fn fast() -> Keepalive {
        Keepalive {
            interval: Duration::from_millis(100),
            timeout: Duration::from_millis(500),
        }
    }

    /// A local stdout that stops reading for many keepalive timeouts (`| less`
    /// paused on a long log) must not make either side declare the other dead.
    #[tokio::test]
    async fn a_slow_local_reader_does_not_starve_the_keepalive() {
        let (server, client_end) = UnixStream::pair().unwrap();
        let server =
            tokio::spawn(async move { serve(server, &PathBuf::from("/bin/sh"), fast()).await });
        let len = 4 << 20;
        let (out_w, mut out_r) = tokio::io::duplex(1024);
        let mut err = Vec::new();
        let reader = tokio::spawn(async move {
            // Eight keepalive timeouts without reading.
            tokio::time::sleep(Duration::from_secs(4)).await;
            let mut out = Vec::new();
            out_r.read_to_end(&mut out).await.unwrap();
            out
        });
        let code = client(
            client_end,
            // Still running while the local reader stalls.
            &plain_header(&format!("head -c {len} /dev/zero; sleep 1")),
            Some(tokio::io::empty()),
            out_w,
            &mut err,
            fast(),
        )
        .await;
        let out = reader.await.unwrap();
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert_eq!(out.len(), len);
        server.await.unwrap().unwrap();
    }

    /// The remote command's output waits for the client instead of piling up
    /// in serve's memory.
    #[tokio::test]
    async fn output_waits_for_a_slow_client() {
        let dir = tempfile_dir();
        let marker = dir.join("written");
        let (server, client_end) = UnixStream::pair().unwrap();
        let server = tokio::spawn(async move {
            serve(server, &PathBuf::from("/bin/sh"), Keepalive::default()).await
        });
        let len = 32 << 20;
        let (out_w, mut out_r) = tokio::io::duplex(64 * 1024);
        let script = format!("head -c {len} /dev/zero; touch '{}'", marker.display());
        let header = plain_header(&script);
        let session = tokio::spawn(async move {
            let mut err = Vec::new();
            let code = client(
                client_end,
                &header,
                Some(tokio::io::empty()),
                out_w,
                &mut err,
                Keepalive::default(),
            )
            .await;
            (code, err)
        });
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(
            !marker.exists(),
            "the whole output was buffered while nobody read it"
        );
        let mut out = Vec::new();
        out_r.read_to_end(&mut out).await.unwrap();
        let (code, err) = session.await.unwrap();
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert_eq!(out.len(), len);
        assert!(marker.exists());
        server.await.unwrap().unwrap();
    }

    /// Counts the bytes read through it.
    struct CountingReader<R> {
        inner: R,
        bytes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl<R: AsyncRead + Unpin> AsyncRead for CountingReader<R> {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let before = buf.filled().len();
            let result = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
            let read = buf.filled().len() - before;
            self.bytes
                .fetch_add(read, std::sync::atomic::Ordering::Relaxed);
            result
        }
    }

    /// Local stdin is read only as fast as the remote command takes it: a
    /// command that does not read its stdin stops the client from reading
    /// more than a bounded amount.
    #[tokio::test]
    async fn stdin_is_read_only_as_fast_as_the_remote_command_takes_it() {
        // With stdin credit the window bounds it (twice over: once the
        // command has exited, its stdin is closed, and what the server held
        // for it is granted back as dropped); without, the queues do.
        for (header, limit) in [
            (header("sleep 1"), 2 * STDIN_WINDOW as usize + 256 * 1024),
            (plain_header("sleep 1"), 16 << 20),
        ] {
            let (server, client_end) = UnixStream::pair().unwrap();
            let server = tokio::spawn(async move {
                serve(server, &PathBuf::from("/bin/sh"), Keepalive::default()).await
            });
            let bytes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let stdin = CountingReader {
                inner: tokio::io::repeat(b'x').take(64 << 20),
                bytes: bytes.clone(),
            };
            let mut err = Vec::new();
            let code = client(
                client_end,
                &header,
                Some(stdin),
                Vec::new(),
                &mut err,
                Keepalive::default(),
            )
            .await;
            let read = bytes.load(std::sync::atomic::Ordering::Relaxed);
            assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
            assert!(read <= limit, "{read} bytes of stdin read ahead");
            server.await.unwrap().unwrap();
        }
    }

    /// A remote command that does not read its stdin for many keepalive
    /// timeouts gets all of it afterwards: the server keeps reading the
    /// connection (and its keepalives) while it holds the client back.
    #[tokio::test]
    async fn a_command_that_reads_its_stdin_late_gets_all_of_it() {
        let len: u64 = 4 << 20;
        let (server, client_end) = UnixStream::pair().unwrap();
        let server =
            tokio::spawn(async move { serve(server, &PathBuf::from("/bin/sh"), fast()).await });
        let mut out = Vec::new();
        let mut err = Vec::new();
        // Ten keepalive timeouts, longer than the stall limit without credit.
        let code = client(
            client_end,
            &header("sleep 5; wc -c"),
            Some(tokio::io::repeat(b'x').take(len)),
            &mut out,
            &mut err,
            fast(),
        )
        .await;
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert_eq!(String::from_utf8_lossy(&out).trim(), len.to_string());
        server.await.unwrap().unwrap();
    }

    /// Input that arrives after the command closed its stdin is granted back
    /// (dropped), so the client is not held back forever.
    #[tokio::test]
    async fn input_for_a_closed_stdin_does_not_hold_the_client() {
        let (server, client_end) = UnixStream::pair().unwrap();
        let server = tokio::spawn(async move {
            serve(server, &PathBuf::from("/bin/sh"), Keepalive::default()).await
        });
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = tokio::time::timeout(
            Duration::from_secs(20),
            client(
                client_end,
                &header("head -c 10 >/dev/null; exec 0<&-; sleep 2; echo done"),
                Some(tokio::io::repeat(b'x').take(8 << 20)),
                &mut out,
                &mut err,
                Keepalive::default(),
            ),
        )
        .await
        .expect("the client was held back");
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert_eq!(out, b"done\n");
        server.await.unwrap().unwrap();
    }

    /// A client that sends more than its window is cut off.
    #[tokio::test]
    async fn a_client_that_overruns_its_window_is_refused() {
        let (server, mut client_end) = UnixStream::pair().unwrap();
        let server = tokio::spawn(async move {
            serve(server, &PathBuf::from("/bin/sh"), Keepalive::default()).await
        });
        frame::write_line(&mut client_end, &header("sleep 30"))
            .await
            .unwrap();
        let first = frame::read_frame(&mut client_end).await.unwrap().unwrap();
        assert_eq!(first.credit(), Some(STDIN_WINDOW));
        let chunk = Frame::new(STDIN, vec![b'x'; 64 * 1024]);
        // Far beyond the window and what the pipe to `sleep` absorbs (the
        // server grants that back).
        let chunks = 4 * STDIN_WINDOW as usize / chunk.payload.len();
        let (mut read_half, mut write_half) = client_end.into_split();
        // Keep reading, so the server's writes never block.
        let drain = tokio::spawn(async move {
            while let Ok(Some(_)) = frame::read_frame(&mut read_half).await {}
        });
        for _ in 0..chunks {
            if frame::write_frame(&mut write_half, &chunk).await.is_err() {
                break;
            }
        }
        let error = tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("the server accepted input beyond the window")
            .unwrap()
            .unwrap_err();
        assert!(format!("{error:#}").contains("window"), "{error:#}");
        drain.abort();
    }

    /// A credit client against a server that predates credit (its first
    /// frame is something else) sends all of its input without a window.
    #[tokio::test]
    async fn a_credit_client_sends_all_of_its_input_to_an_old_server() {
        let len = 3usize << 20;
        let (mut server_end, client_end) = UnixStream::pair().unwrap();
        let server = tokio::spawn(async move {
            frame::read_line(&mut server_end).await.unwrap().unwrap();
            frame::write_frame(&mut server_end, &Frame::new(PING, Vec::new()))
                .await
                .unwrap();
            let mut received = 0;
            loop {
                let frame = frame::read_frame(&mut server_end).await.unwrap().unwrap();
                match frame.kind {
                    STDIN => received += frame.payload.len(),
                    STDIN_EOF => break,
                    _ => {}
                }
            }
            let reply = Frame::new(STDOUT, format!("{received}\n"));
            frame::write_frame(&mut server_end, &reply).await.unwrap();
            frame::write_frame(&mut server_end, &Frame::exit(0))
                .await
                .unwrap();
        });
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = client(
            client_end,
            &header("ignored"),
            Some(tokio::io::repeat(b'x').take(len as u64)),
            &mut out,
            &mut err,
            Keepalive::default(),
        )
        .await;
        server.await.unwrap();
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert_eq!(out, format!("{len}\n").into_bytes());
    }

    /// Yields `data`, then fails.
    struct FailingReader {
        data: Option<Vec<u8>>,
    }

    impl AsyncRead for FailingReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            match self.data.take() {
                Some(data) => {
                    buf.put_slice(&data);
                    std::task::Poll::Ready(Ok(()))
                }
                None => std::task::Poll::Ready(Err(std::io::Error::other("disk on fire"))),
            }
        }
    }

    /// When the local stdin fails, the remote command never sees a clean end
    /// of input: the connection ends without STDIN_EOF, so the server hangs
    /// the command up instead of letting it finish on a truncated input.
    #[tokio::test]
    async fn a_failing_local_stdin_is_not_a_clean_end_of_input() {
        let dir = tempfile_dir();
        let marker = dir.join("finished");
        for header in [
            header(&format!("cat >/dev/null; touch '{}'", marker.display())),
            plain_header(&format!("cat >/dev/null; touch '{}'", marker.display())),
        ] {
            let (server, client_end) = UnixStream::pair().unwrap();
            let server = tokio::spawn(async move {
                serve(server, &PathBuf::from("/bin/sh"), Keepalive::default()).await
            });
            let stdin = FailingReader {
                data: Some(b"partial".to_vec()),
            };
            let mut err = Vec::new();
            let code = client(
                client_end,
                &header,
                Some(stdin),
                Vec::new(),
                &mut err,
                Keepalive::default(),
            )
            .await;
            let err = String::from_utf8_lossy(&err);
            assert_eq!(code, TRANSPORT_FAILURE, "{err}");
            assert!(err.contains("reading local stdin failed"), "{err}");
            assert!(server.await.unwrap().is_err());
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!marker.exists(), "the command took a failed read for EOF");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Pending until `fail` fires, then fails and fires `failed`.
    struct LateFailingReader {
        fail: tokio::sync::oneshot::Receiver<()>,
        failed: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl AsyncRead for LateFailingReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::ready!(std::future::Future::poll(
                std::pin::Pin::new(&mut self.fail),
                cx
            ))
            .ok();
            if let Some(failed) = self.failed.take() {
                let _ = failed.send(());
            }
            std::task::Poll::Ready(Err(std::io::Error::other("disk on fire")))
        }
    }

    /// Fires `writing` at the first write, then takes no bytes until `open`
    /// fires, then all of them.
    struct GatedWriter {
        writing: Option<tokio::sync::oneshot::Sender<()>>,
        open: tokio::sync::oneshot::Receiver<()>,
        opened: bool,
    }

    impl AsyncWrite for GatedWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if let Some(writing) = self.writing.take() {
                let _ = writing.send(());
            }
            if !self.opened {
                let open = std::pin::Pin::new(&mut self.open);
                std::task::ready!(std::future::Future::poll(open, cx)).ok();
                self.opened = true;
            }
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// A stream that fires `eof` when a read finds its end.
    struct EofSignal {
        inner: UnixStream,
        eof: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl AsyncRead for EofSignal {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let before = buf.filled().len();
            std::task::ready!(std::pin::Pin::new(&mut self.inner).poll_read(cx, buf))?;
            if buf.filled().len() == before
                && let Some(eof) = self.eof.take()
            {
                let _ = eof.send(());
            }
            std::task::Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for EofSignal {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    /// An `EXIT` that has already arrived wins over a local stdin failure
    /// that came after it (say a `head -c 5` that stopped reading early).
    ///
    /// Every step is ordered by a signal, on the current-thread runtime: the
    /// client is held writing `hello`, the `EXIT` behind it is queued (the
    /// frame reader has reached the end of the stream after it), and the
    /// stdin failure is queued (the pump sends it in the same poll in which
    /// its read fails) before the client goes on.
    #[tokio::test(flavor = "current_thread")]
    async fn an_exit_already_received_wins_over_a_later_stdin_failure() {
        let (mut server_end, client_end) = UnixStream::pair().unwrap();
        let (eof_tx, eof) = tokio::sync::oneshot::channel();
        let (writing_tx, writing) = tokio::sync::oneshot::channel();
        let (fail_tx, fail) = tokio::sync::oneshot::channel();
        let (failed_tx, failed) = tokio::sync::oneshot::channel();
        let (open_tx, open) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            frame::read_line(&mut server_end).await.unwrap().unwrap();
            for frame in [Frame::new(STDOUT, b"hello".to_vec()), Frame::exit(0)] {
                frame::write_frame(&mut server_end, &frame).await.unwrap();
            }
            server_end.shutdown().await.unwrap();
            writing.await.unwrap();
            eof.await.unwrap();
            fail_tx.send(()).unwrap();
            failed.await.unwrap();
            open_tx.send(()).unwrap();
            server_end
        });
        let mut err = Vec::new();
        let code = tokio::time::timeout(
            Duration::from_secs(10),
            client(
                EofSignal {
                    inner: client_end,
                    eof: Some(eof_tx),
                },
                &plain_header("ignored"),
                Some(LateFailingReader {
                    fail,
                    failed: Some(failed_tx),
                }),
                GatedWriter {
                    writing: Some(writing_tx),
                    open,
                    opened: false,
                },
                &mut err,
                Keepalive::default(),
            ),
        )
        .await
        .expect("the client hung");
        drop(server.await.unwrap());
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
    }

    /// serve's own secrets and settings stay out of the commands it runs.
    #[test]
    fn the_remote_command_does_not_inherit_serve_only_variables() {
        let command = remote_command(Path::new("/bin/sh"), &header("true"));
        let removed: Vec<_> = command
            .as_std()
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect();
        for name in SERVE_ONLY_ENV
            .iter()
            .chain(&["BABYSIT_SESSION_ID", "BABYSIT_NAMESPACE"])
        {
            assert!(removed.iter().any(|r| r == name), "{name} is passed on");
        }
        for name in ["TS_AUTHKEY", "TS_CONTROL_URL", "BABYSIT_SERVE_TRACE"] {
            assert!(SERVE_ONLY_ENV.contains(&name));
        }
    }

    /// Whether the server has dropped its end of `client_end`: writing to a
    /// socket whose peer is gone fails. The probe writes three bytes in
    /// total, less than a frame header, so a reader still holding the
    /// connection waits for more instead of ending on them.
    async fn wait_until_dropped(client_end: &UnixStream) -> bool {
        for byte in [PING, 0, 0] {
            tokio::time::sleep(Duration::from_millis(500)).await;
            match client_end.try_write(&[byte]) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => return true,
                Ok(_) => {}
            }
        }
        false
    }

    /// A client that goes silent without closing (a laptop that lost its
    /// network) must not keep the connection open after the server gives up
    /// on it.
    #[tokio::test]
    async fn a_silent_client_releases_the_connection() {
        let (server, mut client_end) = UnixStream::pair().unwrap();
        let server =
            tokio::spawn(async move { serve(server, &PathBuf::from("/bin/sh"), fast()).await });
        frame::write_line(&mut client_end, &header("sleep 30"))
            .await
            .unwrap();
        let error = server.await.unwrap().unwrap_err();
        assert!(format!("{error:#}").contains("keepalive"), "{error:#}");
        assert!(
            wait_until_dropped(&client_end).await,
            "the server kept the connection of a client it gave up on"
        );
    }

    /// A client that stops reading and pinging while output is pending (the
    /// write to it blocks forever) must not pin the server's writer either.
    #[tokio::test]
    async fn a_client_that_stops_reading_releases_the_connection() {
        let (server, mut client_end) = UnixStream::pair().unwrap();
        let server =
            tokio::spawn(async move { serve(server, &PathBuf::from("/bin/sh"), fast()).await });
        frame::write_line(&mut client_end, &plain_header("head -c 10000000 /dev/zero"))
            .await
            .unwrap();
        let error = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("the server never gave up on a silent client")
            .unwrap()
            .unwrap_err();
        assert!(format!("{error:#}").contains("keepalive"), "{error:#}");
        assert!(
            wait_until_dropped(&client_end).await,
            "a blocked write kept the connection open"
        );
    }

    /// A peer that never reads cannot hold a refusal.
    #[tokio::test]
    async fn a_refusal_gives_up_on_a_peer_that_does_not_read() {
        let (stream, _peer) = tokio::io::duplex(1);
        let message = "x".repeat(1000);
        tokio::time::timeout(
            Duration::from_secs(5),
            refuse_within(stream, &message, Duration::from_millis(100)),
        )
        .await
        .expect("refuse waited for a peer that never reads");
    }

    /// A protocol violation is reported as one, not as a lost connection.
    #[tokio::test]
    async fn a_protocol_error_is_reported_as_such() {
        let (mut server_end, client_end) = UnixStream::pair().unwrap();
        tokio::spawn(async move {
            frame::read_line(&mut server_end).await.unwrap().unwrap();
            server_end
                .write_all(&[STDOUT, 0xff, 0xff, 0xff, 0xff])
                .await
                .unwrap();
            // Keep the connection open until the client gives up.
            let _ = frame::read_frame(&mut server_end).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let mut err = Vec::new();
        let code = client(
            client_end,
            &header("exit 0"),
            Some(tokio::io::empty()),
            Vec::new(),
            &mut err,
            Keepalive::default(),
        )
        .await;
        assert_eq!(code, TRANSPORT_FAILURE);
        let err = String::from_utf8_lossy(&err);
        assert!(err.contains("frame payload too large"), "{err}");
    }

    /// What a restart relies on: every tracked group gets the signal, and a
    /// dropped registration is no longer tracked.
    #[test]
    fn tracked_process_groups_can_be_signalled() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        let groups = ProcessGroups::new();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = nix::unistd::Pid::from_raw(child.id() as i32);
        let registered = groups.register(pgid);
        assert!(groups.contains(pgid));
        groups.signal_all(nix::sys::signal::Signal::SIGKILL);
        assert_eq!(child.wait().unwrap().signal(), Some(9));
        drop(registered);
        assert!(!groups.contains(pgid));
    }

    /// serve tracks the command it runs until the command is gone: through
    /// the SIGKILL that follows a disconnect.
    #[tokio::test]
    async fn serve_tracks_the_running_command() {
        let dir = tempfile_dir();
        let pidfile = dir.join("pid");
        let (server, mut client_end) = UnixStream::pair().unwrap();
        let server = tokio::spawn(async move {
            serve(server, &PathBuf::from("/bin/sh"), Keepalive::default()).await
        });
        // Ignores SIGHUP, so only the SIGKILL ends it.
        let script = format!(
            "trap '' HUP; echo $$ > {}; while :; do sleep 1; done",
            pidfile.display()
        );
        frame::write_line(&mut client_end, &header(&script))
            .await
            .unwrap();
        let pgid = loop {
            if let Ok(text) = std::fs::read_to_string(&pidfile)
                && let Ok(pid) = text.trim().parse::<i32>()
            {
                break nix::unistd::Pid::from_raw(pid);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(RUNNING.contains(pgid));
        drop(client_end);
        assert!(server.await.unwrap().is_err());
        assert!(RUNNING.contains(pgid), "untracked before the SIGKILL");
        for _ in 0..100 {
            if !RUNNING.contains(pgid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the killed command stayed tracked");
    }

    fn tempfile_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "babysit-exec-test-{}-{}",
            std::process::id(),
            crate::session::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
