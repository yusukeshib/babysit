//! Client side of attach/detach plus the small framed wire protocol used on
//! the control socket once a connection upgrades to an attach stream.
//!
//! After a client sends `{"op":"attach","cols":C,"rows":R}\n`, both ends
//! switch to length-prefixed frames: `[tag: u8][len: u32 BE][payload]`.
//!
//!   server → client:  OUTPUT(bytes) · EXIT(signaled u8, code i32 BE) · DETACHED
//!   client → server:  INPUT(bytes) · RESIZE(cols u16 BE, rows u16 BE) · END_INPUT
//!
//! END_INPUT ends the command's input after the input before it (see
//! [`Pane::end_input`](crate::pane::Pane::end_input)). Only the client of a
//! foreground `run` sends it, when its piped stdin reaches EOF: that stdin is
//! the command's, as in `babysit run -- bash -s < script`. An `attach`
//! joins a session other clients may drive and never ends its input. Older
//! workers ignore the frame.
//!
//! A protocol-v1 server sends READY once it has read the hello. Clients send
//! no frames before READY (or, from a pre-protocol server, any first frame),
//! so input never races the server's read of the hello line.
//!
//! The detach hotkey (Ctrl-\ pressed twice) is handled entirely client-side:
//! the client just closes the connection and the worker keeps running.
//! `babysit detach` is the out-of-band equivalent driven from another
//! terminal. Ctrl-\ is used instead of a flow-control key like Ctrl-Q
//! (XON, often swallowed by the terminal) or Ctrl-P (commonly bound by
//! TUIs/shells, e.g. history) so it doesn't collide with the wrapped app.
//! Enhanced keyboard protocols are decoded here too: applications such as pi
//! enable Kitty CSI-u reporting, so Ctrl-\ no longer arrives as byte 0x1c.

use crate::pane::{BACKLOG_CAP, ExitInfo};
use crate::paths::Babysit;
use crate::session::{self, State, Status};
use crate::termquery::QueryScanner;
use anyhow::{Context, Result, anyhow};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use std::io::IsTerminal;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

// server → client
pub const S_OUTPUT: u8 = 1;
pub const S_EXIT: u8 = 2;
pub const S_DETACHED: u8 = 3;
/// Output payload prefixed by its absolute raw-log offset (u64 BE).
pub const S_OUTPUT_OFFSET: u8 = 4;
/// Protocol-v1 attach handshake completed.
pub const S_READY: u8 = 5;
/// Fatal attach/session error; UTF-8 message payload.
pub const S_ERROR: u8 = 6;
// client → server
pub const C_INPUT: u8 = 1;
pub const C_RESIZE: u8 = 2;
pub const C_END_INPUT: u8 = 3;

/// Legacy encoding of the Ctrl-\ detach hotkey (FS, 0x1c), which must be
/// pressed twice. Enhanced keyboard modes encode the same key as an escape
/// sequence; `DetachFilter` handles both forms.
const DETACH_KEY: u8 = 0x1c;
// CSI and a lone Escape share a prefix, so a finite disambiguation timeout is
// unavoidable. Match pi's local-terminal timeout to keep Escape responsive;
// fragments already queued by the terminal are consumed in the same read loop.
const ESCAPE_SEQUENCE_TIMEOUT: Duration = Duration::from_millis(10);
const MAX_WITHHELD_INPUT: usize = 1024;
/// How long a client waits for the session to acknowledge the attach hello
/// before failing. Input is held back until then (see [`attach_since`]).
pub(crate) const ATTACH_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Write one frame: `[tag][len: u32 BE][payload]`.
pub async fn write_frame<W: AsyncWriteExt + Unpin>(
    w: &mut W,
    tag: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut hdr = [0u8; 5];
    hdr[0] = tag;
    hdr[1..].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    w.write_all(&hdr).await?;
    if !payload.is_empty() {
        w.write_all(payload).await?;
    }
    w.flush().await
}

/// Read one frame. `Ok(None)` on a clean EOF (peer closed the connection).
pub async fn read_frame<R: AsyncReadExt + Unpin>(
    r: &mut R,
) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    read_frame_max(r, u32::MAX as usize).await
}

/// Read one frame like [`read_frame`], but fail with `InvalidData` on a
/// payload longer than `max`, before allocating it.
pub async fn read_frame_max<R: AsyncReadExt + Unpin>(
    r: &mut R,
    max: usize,
) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut hdr = [0u8; 5];
    match r.read_exact(&mut hdr).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let tag = hdr[0];
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    if len > max {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("frame of {len} bytes exceeds {max}"),
        ));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        r.read_exact(&mut payload).await?;
    }
    Ok(Some((tag, payload)))
}

/// Reads frames like [`read_frame`], but is cancel-safe: bytes of a frame read
/// before the future is dropped stay buffered for the next call. Use it as a
/// `tokio::select!` branch next to other inputs.
pub struct FrameReader<R> {
    inner: R,
    buf: Vec<u8>,
}

impl<R: AsyncReadExt + Unpin> FrameReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            buf: Vec::new(),
        }
    }

    /// The next frame. `Ok(None)` on EOF at a frame boundary or inside a
    /// header (as [`read_frame`]); an error on EOF inside a payload.
    pub async fn next(&mut self) -> std::io::Result<Option<(u8, Vec<u8>)>> {
        loop {
            let need = match self.buf.get(..5) {
                Some(h) => 5 + u32::from_be_bytes([h[1], h[2], h[3], h[4]]) as usize,
                None => 5,
            };
            if self.buf.len() >= 5 && self.buf.len() >= need {
                let tag = self.buf[0];
                let payload = self.buf[5..need].to_vec();
                self.buf.drain(..need);
                return Ok(Some((tag, payload)));
            }
            self.buf.reserve((need - self.buf.len()).max(8192));
            // `read_buf` is cancel-safe: data is only appended once read.
            if self.inner.read_buf(&mut self.buf).await? == 0 {
                return if self.buf.len() < 5 {
                    Ok(None)
                } else {
                    Err(std::io::ErrorKind::UnexpectedEof.into())
                };
            }
        }
    }
}

#[cfg(test)]
mod frame_reader_tests {
    use super::*;

    /// A frame split across reads survives a cancelled `next()`.
    #[tokio::test]
    async fn frame_reader_is_cancel_safe() {
        let (mut tx, rx) = tokio::io::duplex(64);
        let mut frames = FrameReader::new(rx);
        let mut bytes = vec![S_OUTPUT, 0, 0, 0, 3];
        bytes.extend_from_slice(b"abc");
        tokio::io::AsyncWriteExt::write_all(&mut tx, &bytes[..4])
            .await
            .unwrap();
        // Cancelled after reading part of the header.
        let r = tokio::time::timeout(Duration::from_millis(20), frames.next()).await;
        assert!(r.is_err());
        tokio::io::AsyncWriteExt::write_all(&mut tx, &bytes[4..])
            .await
            .unwrap();
        write_frame(&mut tx, S_EXIT, b"x").await.unwrap();
        drop(tx);
        assert_eq!(
            frames.next().await.unwrap(),
            Some((S_OUTPUT, b"abc".to_vec()))
        );
        assert_eq!(frames.next().await.unwrap(), Some((S_EXIT, b"x".to_vec())));
        assert_eq!(frames.next().await.unwrap(), None);
    }

    #[tokio::test]
    async fn frame_reader_reports_a_cut_payload() {
        let (mut tx, rx) = tokio::io::duplex(64);
        let mut frames = FrameReader::new(rx);
        tokio::io::AsyncWriteExt::write_all(&mut tx, &[S_OUTPUT, 0, 0, 0, 9, b'a'])
            .await
            .unwrap();
        drop(tx);
        assert!(frames.next().await.is_err());
    }
}

pub fn exit_payload(info: Option<ExitInfo>) -> Vec<u8> {
    let (signaled, code) = match info {
        Some(i) => (
            i.signaled,
            i.code.unwrap_or(if i.signaled { 130 } else { 0 }),
        ),
        None => (true, 130),
    };
    let mut p = Vec::with_capacity(5);
    p.push(signaled as u8);
    p.extend_from_slice(&code.to_be_bytes());
    p
}

pub(crate) fn parse_exit(payload: &[u8]) -> i32 {
    parse_exit_status(payload).1
}

/// An EXIT payload as (killed by a signal, exit code).
pub(crate) fn parse_exit_status(payload: &[u8]) -> (bool, i32) {
    if payload.len() == 5 {
        (
            payload[0] != 0,
            i32::from_be_bytes([payload[1], payload[2], payload[3], payload[4]]),
        )
    } else {
        (false, 0)
    }
}

pub(crate) fn resize_payload(cols: u16, rows: u16) -> Vec<u8> {
    let mut p = Vec::with_capacity(4);
    p.extend_from_slice(&cols.to_be_bytes());
    p.extend_from_slice(&rows.to_be_bytes());
    p
}

/// Detach an attached terminal from session `id` (the `babysit detach`
/// subcommand). Tells the worker to drop its currently-attached clients.
pub async fn detach(bs: &Babysit, session: Option<String>, json: bool) -> Result<()> {
    let id = session::resolve(bs, session).await?;
    let response = crate::sub::request(bs, &id, &crate::control::Request::Detach)
        .await
        .with_context(|| format!("detaching clients of session {id}"))?;
    if !response.ok {
        return Err(anyhow!(
            "detaching clients of session {id}: {}",
            response
                .error
                .as_deref()
                .unwrap_or("the session refused the request")
        ));
    }
    if json {
        println!("{}", serde_json::json!({ "detached": true }));
    } else {
        println!("detached clients of session {id}");
    }
    Ok(())
}

/// Resolve a user-supplied selector (id or $BABYSIT_SESSION_ID) and attach to
/// it. Errors if no such session exists — used by `babysit attach`.
pub async fn attach(bs: &Babysit, session: Option<String>) -> Result<i32> {
    attach_from(bs, session, Start::Backlog).await
}

/// Where an attach starts streaming output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// Replay the bounded raw backlog first (rebuilds a terminal display).
    Backlog,
    /// Only output from this raw-log byte offset on (no replay).
    Offset(u64),
    /// Only output produced after attaching.
    Now,
}

/// [`attach`] with an explicit start position (`attach --since/--from-now`).
pub async fn attach_from(bs: &Babysit, session: Option<String>, start: Start) -> Result<i32> {
    let id = session::resolve(bs, session).await?;
    let since = match start {
        Start::Backlog => None,
        Start::Offset(offset) => Some(offset),
        Start::Now => Some(
            tokio::fs::metadata(bs.output_log_path(&id))
                .await
                .map(|meta| meta.len())
                .unwrap_or(0),
        ),
    };
    attach_since(bs, id, since, false).await
}

/// Attach the current terminal to the session with the exact id `id` and
/// stream until the wrapped command exits, the user detaches (Ctrl-\
/// Ctrl-\), or `babysit detach` kicks us off. Returns the wrapped command's
/// exit code on exit, else 0.
///
/// Does not pre-check that the session exists: `connect_session` waits for the
/// worker to bind its socket, so this is safe to call right after spawning a
/// worker (the `babysit run` path) before the session dir is written.
pub async fn attach_to(bs: &Babysit, id: String) -> Result<i32> {
    attach_since(bs, id, None, false).await
}

/// [`attach_to`] for the client of a foreground `run`: its stdin is the
/// command's, so when piped stdin reaches EOF the command's input ends too
/// (`END_INPUT`, see the module docs). A terminal's stdin never ends it.
pub async fn attach_run(bs: &Babysit, id: String) -> Result<i32> {
    attach_since(bs, id, None, true).await
}

/// `since`: stream only output from this raw-log offset on, without the
/// backlog replay. `end_input`: see [`attach_run`].
async fn attach_since(
    bs: &Babysit,
    id: String,
    since: Option<u64>,
    end_input: bool,
) -> Result<i32> {
    let mut stream = match connect_session(bs, &id, ATTACH_CONNECT_PATIENCE).await? {
        Connection::Connected(stream) => stream,
        // Session already finished before we could attach: print whatever the
        // log captured and report the recorded exit code.
        Connection::Finished => return fallback_finished(bs, &id, since).await,
        Connection::SupervisorGone => return Err(supervisor_gone(&id)),
    };

    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    let mut hello = serde_json::json!({"op": "attach", "cols": cols, "rows": rows, "protocol": 1});
    if let Some(since) = since {
        hello["since"] = since.into();
    }
    let hello = format!("{hello}\n");
    stream.write_all(hello.as_bytes()).await?;
    stream.flush().await?;

    let stdin_is_terminal = std::io::stdin().is_terminal();
    let end_input = end_input && !stdin_is_terminal;
    let stdout_is_terminal = std::io::stdout().is_terminal();
    let session_tty = session::read_tty(bs, &id).await.unwrap_or(true);

    // Registered before raw mode is entered: from here on these signals end
    // the attach through the normal path, which restores the terminal.
    let mut winch = signal(SignalKind::window_change())?;
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sighup = signal(SignalKind::hangup())?;

    // Raw mode only when stdin is a real terminal (skipped under pipes/tests).
    let raw = if stdin_is_terminal {
        RawGuard::enter().ok()
    } else {
        None
    };
    // A `--no-tty` session's output has bare `\n` line ends. In raw mode the
    // terminal no longer turns them into `\r\n` (output processing is off),
    // so translate them as a PTY would have, like the worker does for its
    // virtual screen. Piped stdout gets the bytes unchanged.
    let translate_newlines = raw.is_some() && stdout_is_terminal && !session_tty;
    // Terminal cleanup is written only to a terminal: piped stdout carries
    // the session's output and nothing else.
    let clean_terminal = stdout_is_terminal;
    // The terminal must not answer the session's status queries: the worker
    // answers them for a PTY session, and a pipe session has no terminal to
    // ask (see `termquery`). Piped stdout gets the bytes unchanged.
    let mut queries = stdout_is_terminal.then(QueryScanner::default);
    let mut show = |bytes: &[u8]| -> bool {
        let stripped;
        let bytes = match queries.as_mut() {
            Some(queries) => {
                stripped = queries.strip(bytes);
                stripped.as_slice()
            }
            None => bytes,
        };
        if translate_newlines {
            stdout_closed(&crate::render::onlcr(bytes))
        } else {
            stdout_closed(bytes)
        }
    };

    let (rd, mut wr) = stream.into_split();
    // Cancel-safe: input and timers win the select below mid-frame.
    let mut frames = FrameReader::new(rd);
    let mut stdin_open = true;
    // False once a write to the session failed: the worker closed the
    // connection (it sent EXIT or DETACHED, which may still be unread). Input
    // and resizes are then dropped, and frames are read until EXIT, DETACHED
    // or EOF, so the exit code is not lost.
    let mut input_open = true;

    // Blocking stdin lives on a std thread; it streams chunks to the async
    // side over a channel.
    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    std::thread::spawn(move || {
        use std::io::Read;
        let stdin = std::io::stdin();
        let mut lock = stdin.lock();
        let mut buf = [0u8; 4096];
        loop {
            match lock.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if stdin_tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    // Carries a first Ctrl-\ and partial enhanced-key escape sequences across
    // stdin chunks. A short timeout keeps a lone Escape responsive. Only for a
    // terminal: piped stdin is data, forwarded byte for byte, and the hotkey
    // and escape handling would swallow or regroup it.
    let mut detach_filter = stdin_is_terminal.then(DetachFilter::default);
    let escape_timeout = tokio::time::sleep(Duration::from_secs(24 * 60 * 60));
    tokio::pin!(escape_timeout);
    let exit_code: i32;
    // Whether the wrapped program may still hold terminal modes (alt-screen,
    // enhanced keyboard, …) that it never tore down for us: we left it
    // running (detached, worker vanished, the client got SIGTERM or SIGHUP)
    // or a signal killed it (`kill`, `--timeout`, `--idle-timeout`). Then we
    // clean the terminal ourselves afterwards.
    let mut restore_terminal = false;
    // Nothing is sent until the session has read the hello line. The client
    // writes the hello and then input as separate frames; a session that is
    // slow to read can receive both in one read, and supervisors before 0.24.7
    // dropped whatever the hello read had buffered past the line. S_READY
    // (protocol v1) or any first frame from a pre-protocol supervisor means
    // the hello was consumed, so input written afterwards cannot be lost.
    let mut ready = false;
    let handshake_deadline = tokio::time::sleep(ATTACH_HANDSHAKE_TIMEOUT);
    tokio::pin!(handshake_deadline);

    loop {
        tokio::select! {
            frame = frames.next() => match frame {
                Ok(Some((S_READY, _))) => ready = true,
                Ok(Some((S_OUTPUT, payload))) => {
                    ready = true;
                    if show(&payload) { exit_code = STDOUT_CLOSED_EXIT; break; }
                }
                Ok(Some((S_OUTPUT_OFFSET, payload))) if payload.len() >= 8 => {
                    ready = true;
                    if show(&payload[8..]) { exit_code = STDOUT_CLOSED_EXIT; break; }
                }
                Ok(Some((S_ERROR, payload))) => {
                    return Err(anyhow!("attach failed: {}", String::from_utf8_lossy(&payload)));
                }
                Ok(Some((S_EXIT, payload))) => {
                    let (signaled, code) = parse_exit_status(&payload);
                    exit_code = code;
                    restore_terminal = signaled;
                    break;
                }
                Ok(Some((S_DETACHED, _))) => { exit_code = 0; restore_terminal = true; break; }
                Ok(Some(_)) => ready = true,
                Ok(None) | Err(_) if !ready => {
                    // Closed during the handshake: nothing was sent yet.
                    if session_finished(bs, &id).await {
                        return fallback_finished(bs, &id, since).await;
                    }
                    return Err(anyhow!("session {id} closed the attach before it was ready"));
                }
                Ok(None) | Err(_) => {
                    // Worker closed unexpectedly; fall back to the recorded code.
                    exit_code = recorded_exit_code(bs, &id).await;
                    restore_terminal = true;
                    break;
                }
            },
            _ = &mut handshake_deadline, if !ready => {
                return Err(anyhow!(
                    "session {id} did not acknowledge the attach within {}s; no input was sent",
                    ATTACH_HANDSHAKE_TIMEOUT.as_secs()
                ));
            },
            // Read even after the input side closed, so the detach hotkey
            // keeps working; the bytes are dropped then.
            chunk = stdin_rx.recv(), if stdin_open && ready => match chunk {
                Some(bytes) => {
                    let Some(filter) = detach_filter.as_mut() else {
                        send_input(&mut wr, &mut input_open, C_INPUT, &bytes).await;
                        continue;
                    };
                    let (forward, do_detach) = filter.push(&bytes);
                    send_input(&mut wr, &mut input_open, C_INPUT, &forward).await;
                    if do_detach { exit_code = 0; restore_terminal = true; break; }
                    if filter.has_partial_escape() {
                        escape_timeout.as_mut().reset(
                            tokio::time::Instant::now() + ESCAPE_SEQUENCE_TIMEOUT,
                        );
                    }
                }
                // stdin closed; keep streaming output. A held-back first
                // Ctrl-\ or escape prefix is input too: send it.
                None => {
                    stdin_open = false;
                    if let Some(filter) = detach_filter.as_mut() {
                        let rest = filter.flush_partial_escape();
                        send_input(&mut wr, &mut input_open, C_INPUT, &rest).await;
                    }
                    if end_input && input_open && write_frame(&mut wr, C_END_INPUT, &[]).await.is_err() {
                        input_open = false;
                    }
                }
            },
            _ = &mut escape_timeout, if detach_filter.as_ref().is_some_and(DetachFilter::has_partial_escape) => {
                if let Some(filter) = detach_filter.as_mut() {
                    let forward = filter.flush_partial_escape();
                    send_input(&mut wr, &mut input_open, C_INPUT, &forward).await;
                }
            },
            _ = winch.recv(), if ready => {
                if let Ok((c, r)) = crossterm::terminal::size() {
                    send_input(&mut wr, &mut input_open, C_RESIZE, &resize_payload(c, r)).await;
                }
            }
            _ = sigterm.recv() => {
                exit_code = SIGNAL_EXIT_BASE + SignalKind::terminate().as_raw_value();
                restore_terminal = true;
                break;
            }
            _ = sighup.recv() => {
                exit_code = SIGNAL_EXIT_BASE + SignalKind::hangup().as_raw_value();
                restore_terminal = true;
                break;
            }
        }
    }

    if restore_terminal && clean_terminal {
        restore_terminal_modes();
    }
    drop(raw);
    Ok(exit_code)
}

/// Write one client frame to the session unless an earlier write failed.
/// A failed write means the worker closed the connection; `open` turns false
/// and later input is dropped, while the caller keeps reading frames.
async fn send_input<W: AsyncWriteExt + Unpin>(
    wr: &mut W,
    open: &mut bool,
    tag: u8,
    payload: &[u8],
) {
    if *open && !payload.is_empty() && write_frame(wr, tag, payload).await.is_err() {
        *open = false;
    }
}

/// Exit codes for a client ended by a signal: what a shell reports for a
/// process killed by it (128 + signal number).
const SIGNAL_EXIT_BASE: i32 = 128;

/// Exit code when stdout's reader went away: what a shell reports for a
/// process killed by SIGPIPE (128 + 13).
const STDOUT_CLOSED_EXIT: i32 = 141;

/// Write session output to stdout. True when stdout's reader is gone (the
/// attach client catches SIGPIPE, so the write fails with EPIPE): the client
/// then stops, leaving the session running; dropping the raw-mode guard
/// restores the terminal.
fn stdout_closed(bytes: &[u8]) -> bool {
    use std::io::Write as _;
    let mut out = std::io::stdout();
    let result = out.write_all(bytes).and_then(|()| out.flush());
    matches!(result, Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe)
}

/// After detaching (or the worker vanishing), the wrapped program is still
/// running and never reset the terminal modes it had enabled, so the shell we
/// return to would be left in alt-screen / mouse / bracketed-paste /
/// enhanced-keyboard mode. Emit a best-effort cleanup, like tmux does on
/// detach. Harmless if the program hadn't enabled these.
pub(crate) fn restore_terminal_modes() {
    use std::io::Write as _;
    // exit alt screens; show cursor; disable mouse (1000/1002/1003/1006/1015);
    // disable bracketed paste (2004) and focus reporting (1004); pop the kitty
    // keyboard protocol stack; reset SGR; carriage return.
    const CLEANUP: &[u8] = b"\x1b[?1049l\x1b[?25h\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1015l\x1b[?2004l\x1b[?1004l\x1b[<u\x1b[0m\r";
    let mut out = std::io::stdout();
    let _ = out.write_all(CLEANUP);
    let _ = out.flush();
}

/// How long an attach waits for a session's worker to bind its socket.
pub(crate) const ATTACH_CONNECT_PATIENCE: Duration = Duration::from_secs(3);

/// Outcome of [`connect_session`].
pub(crate) enum Connection {
    /// Connected to the worker's control socket.
    Connected(UnixStream),
    /// The session reached a terminal state; no socket is coming. Its log and
    /// status on disk are final.
    Finished,
    /// The session is recorded as live, but its supervisor process is gone
    /// (it crashed or was killed), so no socket is coming either.
    SupervisorGone,
}

impl Connection {
    /// The stream, or the error a one-shot request reports for a session that
    /// cannot be reached.
    pub(crate) fn stream(self, id: &str) -> Result<UnixStream> {
        match self {
            Connection::Connected(stream) => Ok(stream),
            Connection::Finished => Err(anyhow!("session {id} is no longer running")),
            Connection::SupervisorGone => Err(supervisor_gone(id)),
        }
    }
}

pub(crate) fn supervisor_gone(id: &str) -> anyhow::Error {
    anyhow!("session {id} supervisor is not running")
}

/// Connect to a session's control socket, retrying for up to `patience`
/// while the worker is still binding it (fork, exec and PTY spawn right after
/// `run`). Stops retrying as soon as the session is finished or its
/// supervisor is dead. Probes the legacy socket location too, so upgraded
/// clients reach older workers.
pub(crate) async fn connect_session(
    bs: &Babysit,
    id: &str,
    patience: Duration,
) -> Result<Connection> {
    const RETRY: Duration = Duration::from_millis(40);
    let paths = [
        bs.control_socket_path(id),
        bs.legacy_control_socket_path(id),
    ];
    let deadline = tokio::time::Instant::now() + patience;
    let mut last_error = None;
    loop {
        for path in &paths {
            match UnixStream::connect(path).await {
                Ok(stream) => return Ok(Connection::Connected(stream)),
                Err(error) => last_error = Some(error),
            }
        }
        if let Some(outcome) = unreachable_session(bs, id).await {
            return Ok(outcome);
        }
        if tokio::time::Instant::now() + RETRY > deadline {
            break;
        }
        tokio::time::sleep(RETRY).await;
    }
    let error = last_error.unwrap_or_else(|| std::io::ErrorKind::NotFound.into());
    Err(anyhow::Error::new(error).context(format!(
        "could not connect to session {id} (control sockets {} or {})",
        paths[0].display(),
        paths[1].display()
    )))
}

/// Why session `id` will never bind its socket, if that is known: it
/// finished, or its supervisor died while the session is recorded as live.
async fn unreachable_session(bs: &Babysit, id: &str) -> Option<Connection> {
    let status = session::read_status(bs, id).await.ok()?;
    if status.state.is_terminal() {
        return Some(Connection::Finished);
    }
    let meta = session::read_meta(bs, id).await.ok()?;
    if session::is_pid_alive(meta.babysit_pid) {
        return None;
    }
    // The worker writes its terminal state before it exits; read the status
    // again so a worker that just finished is not reported as dead.
    match session::read_status(bs, id).await {
        Ok(status) if status.state.is_terminal() => Some(Connection::Finished),
        _ => Some(Connection::SupervisorGone),
    }
}

async fn session_finished(bs: &Babysit, id: &str) -> bool {
    session::read_status(bs, id)
        .await
        .map(|s| s.state.is_terminal())
        .unwrap_or(false)
}

async fn recorded_exit_code(bs: &Babysit, id: &str) -> i32 {
    exit_code_from_status(session::read_status(bs, id).await.ok())
}

fn exit_code_from_status(status: Option<Status>) -> i32 {
    match status {
        // An exit without a code is never a success.
        Some(s) => s
            .exit_code
            .unwrap_or(if s.state == State::Killed { 130 } else { 1 }),
        None => 0,
    }
}

/// The session finished before we attached: print the captured log and
/// return the recorded exit code, so `babysit run -- <quick cmd>` still
/// behaves. Like a live attach, output starts at `since`, or else replays at
/// most the last [`BACKLOG_CAP`] bytes; it is streamed, not loaded whole.
async fn fallback_finished(bs: &Babysit, id: &str, since: Option<u64>) -> Result<i32> {
    if let Ok(mut file) = tokio::fs::File::open(bs.output_log_path(id)).await {
        let len = file.metadata().await.map(|meta| meta.len()).unwrap_or(0);
        let start = match since {
            Some(offset) => offset.min(len),
            None => len.saturating_sub(BACKLOG_CAP as u64),
        };
        if file.seek(std::io::SeekFrom::Start(start)).await.is_ok() {
            let mut out = tokio::io::stdout();
            // As in a live attach, a terminal must not answer the recorded
            // status queries.
            let mut queries = std::io::stdout().is_terminal().then(QueryScanner::default);
            let mut file = file.take(len - start);
            let mut buf = vec![0u8; 64 * 1024];
            // Best effort, as before: a reader that went away just ends it.
            loop {
                let n = match file.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let written = match queries.as_mut() {
                    Some(queries) => out.write_all(&queries.strip(&buf[..n])).await,
                    None => out.write_all(&buf[..n]).await,
                };
                if written.is_err() {
                    break;
                }
            }
            let _ = out.flush().await;
        }
    }
    Ok(recorded_exit_code(bs, id).await)
}

/// Streaming filter for the `Ctrl-\ Ctrl-\` detach sequence.
///
/// Most programs leave Ctrl-\ in its legacy one-byte form (0x1c), but TUIs can
/// ask the terminal for enhanced key reporting. In particular, pi requests
/// Kitty keyboard protocol flags 1+2+4, making the same key arrive as CSI-u
/// press/release events such as `ESC [ 92 ; 5 u` and `ESC [ 92 ; 5 : 3 u`.
/// xterm's modifyOtherKeys form is accepted as well.
#[derive(Default)]
pub(crate) struct DetachFilter {
    /// The first detach press and any repeat/release events belonging to it.
    withheld: Vec<u8>,
    /// A possibly incomplete CSI sequence split across stdin reads.
    escape: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DetachEvent {
    Press,
    RepeatOrRelease,
}

impl DetachFilter {
    pub(crate) fn push(&mut self, chunk: &[u8]) -> (Vec<u8>, bool) {
        let mut out = Vec::with_capacity(self.withheld.len() + chunk.len());

        for &byte in chunk {
            if !self.escape.is_empty() {
                self.escape.push(byte);
                let not_csi = self.escape.len() == 2 && byte != b'[';
                let csi_complete = self.escape.len() >= 3 && (0x40..=0x7e).contains(&byte);
                let too_long = self.escape.len() > 128;
                if not_csi || csi_complete || too_long {
                    let sequence = std::mem::take(&mut self.escape);
                    if self.handle_token(&sequence, &mut out) {
                        return (out, true);
                    }
                }
            } else if byte == 0x1b {
                self.escape.push(byte);
            } else if self.handle_token(&[byte], &mut out) {
                return (out, true);
            }
        }

        (out, false)
    }

    pub(crate) fn has_partial_escape(&self) -> bool {
        !self.escape.is_empty()
    }

    pub(crate) fn discard_pending(&mut self) {
        self.withheld.clear();
        self.escape.clear();
    }

    pub(crate) fn flush_partial_escape(&mut self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.withheld.len() + self.escape.len());
        let sequence = std::mem::take(&mut self.escape);
        self.handle_other(&sequence, &mut out);
        out
    }

    fn handle_token(&mut self, token: &[u8], out: &mut Vec<u8>) -> bool {
        let event = if token == [DETACH_KEY] {
            Some(DetachEvent::Press)
        } else {
            enhanced_detach_event(token)
        };

        match event {
            Some(DetachEvent::Press) if !self.withheld.is_empty() => true,
            Some(DetachEvent::Press) => {
                self.withheld.extend_from_slice(token);
                false
            }
            Some(DetachEvent::RepeatOrRelease)
                if !self.withheld.is_empty()
                    && self.withheld.len() + token.len() <= MAX_WITHHELD_INPUT =>
            {
                self.withheld.extend_from_slice(token);
                false
            }
            _ => {
                self.handle_other(token, out);
                false
            }
        }
    }

    fn handle_other(&mut self, token: &[u8], out: &mut Vec<u8>) {
        out.append(&mut self.withheld);
        out.extend_from_slice(token);
    }
}

fn enhanced_detach_event(sequence: &[u8]) -> Option<DetachEvent> {
    if !sequence.starts_with(b"\x1b[") {
        return None;
    }

    if sequence.ends_with(b"u") {
        let body = &sequence[2..sequence.len() - 1];
        let mut params = body.split(|&byte| byte == b';');
        let codepoint = parse_decimal(params.next()?.split(|&byte| byte == b':').next()?)?;
        let mut modifier_and_event = params.next()?.split(|&byte| byte == b':');
        let modifier = parse_decimal(modifier_and_event.next()?)?.checked_sub(1)?;
        let event = match modifier_and_event.next() {
            Some(value) => Some(parse_decimal(value)?),
            None => None,
        };

        if codepoint != b'\\' as u16 || modifier & !(64 | 128) != 4 {
            return None;
        }
        return match event.unwrap_or(1) {
            1 => Some(DetachEvent::Press),
            2 | 3 => Some(DetachEvent::RepeatOrRelease),
            _ => None,
        };
    }

    // xterm modifyOtherKeys: CSI 27 ; modifier ; codepoint ~
    if sequence.ends_with(b"~") {
        let body = &sequence[2..sequence.len() - 1];
        let mut params = body.split(|&byte| byte == b';');
        let prefix = parse_decimal(params.next()?)?;
        let modifier = parse_decimal(params.next()?)?.checked_sub(1)?;
        let codepoint = parse_decimal(params.next()?)?;
        if prefix == 27 && codepoint == b'\\' as u16 && modifier & !(64 | 128) == 4 {
            return Some(DetachEvent::Press);
        }
    }

    None
}

fn parse_decimal(bytes: &[u8]) -> Option<u16> {
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0u16;
    for &byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add((byte - b'0') as u16)?;
    }
    Some(value)
}

/// RAII guard that puts the terminal in raw mode and restores it on drop.
pub(crate) struct RawGuard;

impl RawGuard {
    pub(crate) fn enter() -> Result<Self> {
        enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
    }
}

#[cfg(test)]
mod tests {
    use super::{DetachFilter, MAX_WITHHELD_INPUT};

    const K: u8 = 0x1c; // Ctrl-\
    const KITTY_PRESS: &[u8] = b"\x1b[92;5u";
    const KITTY_REPEAT: &[u8] = b"\x1b[92;5:2u";
    const KITTY_RELEASE: &[u8] = b"\x1b[92;5:3u";

    #[test]
    fn passes_normal_input() {
        let mut filter = DetachFilter::default();
        assert_eq!(filter.push(b"hello"), (b"hello".to_vec(), false));
    }

    #[test]
    fn detects_legacy_detach_sequence_in_one_chunk() {
        let mut filter = DetachFilter::default();
        assert_eq!(filter.push(&[K, K]), (vec![], true));
    }

    #[test]
    fn detects_legacy_detach_sequence_across_chunks() {
        let mut filter = DetachFilter::default();
        assert_eq!(filter.push(&[K]), (vec![], false));
        assert_eq!(filter.push(&[K]), (vec![], true));
    }

    #[test]
    fn lone_legacy_ctrl_backslash_then_other_is_forwarded() {
        let mut filter = DetachFilter::default();
        assert_eq!(filter.push(&[K, b'a']), (vec![K, b'a'], false));
    }

    #[test]
    fn detects_kitty_detach_while_ignoring_repeat_and_release_events() {
        let mut filter = DetachFilter::default();
        let input = [KITTY_PRESS, KITTY_REPEAT, KITTY_RELEASE, KITTY_PRESS].concat();
        assert_eq!(filter.push(&input), (vec![], true));
    }

    #[test]
    fn detects_fragmented_kitty_detach_sequence() {
        let mut filter = DetachFilter::default();
        assert_eq!(filter.push(b"\x1b[92;"), (vec![], false));
        assert!(filter.has_partial_escape());
        assert_eq!(filter.push(b"5u"), (vec![], false));
        assert!(!filter.has_partial_escape());
        assert_eq!(filter.push(KITTY_RELEASE), (vec![], false));
        assert_eq!(filter.push(KITTY_PRESS), (vec![], true));
    }

    #[test]
    fn forwards_a_lone_kitty_ctrl_backslash_when_another_key_arrives() {
        let mut filter = DetachFilter::default();
        let input = [KITTY_PRESS, KITTY_RELEASE, b"a"].concat();
        assert_eq!(
            filter.push(&input),
            ([KITTY_PRESS, KITTY_RELEASE, b"a"].concat(), false)
        );
    }

    #[test]
    fn bounds_withheld_repeat_events_and_forwards_them_in_order() {
        let mut filter = DetachFilter::default();
        assert_eq!(filter.push(KITTY_PRESS), (vec![], false));

        let mut expected = KITTY_PRESS.to_vec();
        let forwarded = loop {
            expected.extend_from_slice(KITTY_REPEAT);
            let (forward, detach) = filter.push(KITTY_REPEAT);
            assert!(!detach);
            if !forward.is_empty() {
                break forward;
            }
            assert!(filter.withheld.len() <= MAX_WITHHELD_INPUT);
        };

        assert_eq!(forwarded, expected);
        assert!(filter.withheld.is_empty());
    }

    #[test]
    fn accepts_kitty_alternate_keys_locks_and_xterm_encoding() {
        let mut filter = DetachFilter::default();
        assert_eq!(filter.push(b"\x1b[92:124:92;69u"), (vec![], false));
        assert_eq!(filter.push(b"\x1b[27;5;92~"), (vec![], true));
    }

    #[test]
    fn forwards_non_matching_and_timed_out_escape_sequences() {
        let mut filter = DetachFilter::default();
        assert_eq!(filter.push(b"\x1b[97;5u"), (b"\x1b[97;5u".to_vec(), false));
        assert_eq!(filter.push(b"\x1b["), (vec![], false));
        assert_eq!(filter.flush_partial_escape(), b"\x1b[".to_vec());
    }
}
