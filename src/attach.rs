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

#[cfg(test)]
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
    let stream = match connect_session(bs, &id, ATTACH_CONNECT_PATIENCE).await? {
        Connection::Connected(stream) => stream,
        // Session already finished before we could attach: print whatever the
        // log captured and report the recorded exit code.
        Connection::Finished => return fallback_finished(bs, &id, since).await,
        Connection::SupervisorGone => return Err(supervisor_gone(&id)),
    };
    let session_tty = session::read_tty(bs, &id).await.unwrap_or(true);
    let mut terminal = Terminal::enter()?;
    terminal.output.set_session_tty(session_tty);
    // Dropping `terminal` restores the terminal after an error (see
    // [`Terminal`]).
    attach_stream(bs, &id, since, end_input, stream, &mut terminal).await
}

/// The attach hello: the client's size (`0x0` for none, see
/// [`Terminal::size`]), the protocol and the start offset.
fn attach_hello(size: (u16, u16), since: Option<u64>) -> String {
    let (cols, rows) = size;
    let mut hello = serde_json::json!({"op": "attach", "cols": cols, "rows": rows, "protocol": 1});
    if let Some(since) = since {
        hello["since"] = since.into();
    }
    format!("{hello}\n")
}

/// The local attach loop on a connected control socket.
async fn attach_stream(
    bs: &Babysit,
    id: &str,
    since: Option<u64>,
    end_input: bool,
    mut stream: UnixStream,
    terminal: &mut Terminal,
) -> Result<i32> {
    let hello = attach_hello(terminal.size(), since);
    // A worker whose command exited at once may close the connection before
    // it reads the hello; the write then fails (`EPIPE`). That is a close
    // during the handshake, like the read below seeing EOF.
    if write_hello(&mut stream, hello.as_bytes()).await.is_err() {
        return closed_during_handshake(bs, id, since).await;
    }
    let end_input = end_input && !terminal.stdin_is_terminal();

    let (rd, mut wr) = stream.into_split();
    // Cancel-safe: input and timers win the select below mid-frame.
    let mut frames = FrameReader::new(rd);
    // False once a write to the session failed: the worker closed the
    // connection (it sent EXIT or DETACHED, which may still be unread). Input
    // and resizes are then dropped, and frames are read until EXIT, DETACHED
    // or EOF, so the exit code is not lost.
    let mut input_open = true;
    // Nothing is sent until the session has read the hello line. The client
    // writes the hello and then input as separate frames; a session that is
    // slow to read can receive both in one read, and supervisors before 0.24.7
    // dropped whatever the hello read had buffered past the line. S_READY
    // (protocol v1) or any first frame from a pre-protocol supervisor means
    // the hello was consumed, so input written afterwards cannot be lost.
    let mut ready = false;
    let handshake_deadline = tokio::time::sleep(ATTACH_HANDSHAKE_TIMEOUT);
    tokio::pin!(handshake_deadline);

    // The exit code, and whether the wrapped program may still hold terminal
    // modes (alt-screen, enhanced keyboard, …) that it never tore down for
    // us: we left it running (detached, worker vanished, the client got
    // SIGTERM or SIGHUP) or a signal killed it (`kill`, `--timeout`,
    // `--idle-timeout`). Then we clean the terminal ourselves afterwards.
    let (exit_code, restore) = loop {
        tokio::select! {
            frame = frames.next() => match frame {
                Ok(Some((S_READY, _))) => ready = true,
                Ok(Some((S_OUTPUT, payload))) => {
                    ready = true;
                    if stdout_gone(terminal.output.show(&payload)) { break (STDOUT_CLOSED_EXIT, false); }
                }
                Ok(Some((S_OUTPUT_OFFSET, payload))) if payload.len() >= 8 => {
                    ready = true;
                    if stdout_gone(terminal.output.show(&payload[8..])) { break (STDOUT_CLOSED_EXIT, false); }
                }
                Ok(Some((S_ERROR, payload))) => {
                    // Once output was shown, the caller's `Terminal` cleans
                    // up as it is dropped.
                    return Err(anyhow!("attach failed: {}", String::from_utf8_lossy(&payload)));
                }
                Ok(Some((S_EXIT, payload))) => {
                    let (signaled, code) = parse_exit_status(&payload);
                    break (code, signaled);
                }
                Ok(Some((S_DETACHED, _))) => break (0, true),
                Ok(Some(_)) => ready = true,
                Ok(None) | Err(_) if !ready => return closed_during_handshake(bs, id, since).await,
                Ok(None) | Err(_) => {
                    // Worker closed unexpectedly; fall back to the recorded code.
                    break (recorded_exit_code(bs, id).await, true);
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
            event = terminal.input.next(), if ready => {
                let sent = match event {
                    InputEvent::Data(bytes) => {
                        send_input(&mut wr, &mut input_open, C_INPUT, &bytes, terminal).await
                    }
                    InputEvent::Detach(bytes) => {
                        // Best effort: the user leaves either way.
                        if input_open && !bytes.is_empty() {
                            write_frame_now(&mut wr, C_INPUT, &bytes).await;
                        }
                        break (0, true);
                    }
                    // stdin closed; keep streaming output.
                    InputEvent::End(rest) => {
                        let mut sent =
                            send_input(&mut wr, &mut input_open, C_INPUT, &rest, terminal).await;
                        if sent.is_ok() && end_input && input_open {
                            sent = send_frame(&mut wr, C_END_INPUT, &[], terminal)
                                .await
                                .map(|result| input_open = result.is_ok());
                        }
                        sent
                    }
                };
                if let Err(interrupt) = sent {
                    break (interrupt.exit_code(), true);
                }
            },
            signal = terminal.signals.next(ready) => match signal {
                TerminalSignal::Resize(cols, rows) => {
                    let payload = resize_payload(cols, rows);
                    if let Err(interrupt) =
                        send_input(&mut wr, &mut input_open, C_RESIZE, &payload, terminal).await
                    {
                        break (interrupt.exit_code(), true);
                    }
                }
                TerminalSignal::Exit(code) => break (code, true),
            },
        }
    };
    terminal.finish(restore);
    Ok(exit_code)
}

/// Write one client frame to the session unless an earlier write failed,
/// honoring signals and the detach hotkey meanwhile (see [`send_frame`]).
/// A failed write means the worker closed the connection; `open` turns false
/// and later input is dropped, while the caller keeps reading frames.
async fn send_input<W: AsyncWriteExt + Unpin>(
    wr: &mut W,
    open: &mut bool,
    tag: u8,
    payload: &[u8],
    terminal: &mut Terminal,
) -> std::result::Result<(), Interrupt> {
    if *open && !payload.is_empty() && send_frame(wr, tag, payload, terminal).await?.is_err() {
        *open = false;
    }
    Ok(())
}

/// What ended an attach while it waited for something else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Interrupt {
    /// The detach hotkey.
    Detach,
    /// SIGTERM or SIGHUP (see [`TerminalSignal::Exit`]).
    Exit(i32),
}

impl Interrupt {
    /// The attach's exit code.
    pub(crate) fn exit_code(self) -> i32 {
        match self {
            Self::Detach => 0,
            Self::Exit(code) => code,
        }
    }
}

/// Run `work` (typically a write to the session) while still honoring
/// SIGTERM, SIGHUP and, for a terminal, the detach hotkey. A write blocks
/// once the session stops reading its input, possibly for good; the attach
/// must still end promptly then. An interrupted write is abandoned half
/// done, so the caller must drop the connection.
///
/// A terminal's keystrokes read meanwhile are appended to `typed` (input
/// that follows the write). Piped stdin is not read meanwhile: it stays
/// queued.
pub(crate) async fn unless_interrupted<T>(
    work: impl std::future::Future<Output = T>,
    terminal: &mut Terminal,
    typed: &mut Vec<u8>,
) -> std::result::Result<T, Interrupt> {
    tokio::pin!(work);
    let interactive = terminal.stdin_is_terminal();
    loop {
        tokio::select! {
            result = &mut work => return Ok(result),
            event = terminal.input.next(), if interactive => match event {
                InputEvent::Detach(_) => return Err(Interrupt::Detach),
                InputEvent::Data(bytes) | InputEvent::End(bytes) => typed.extend_from_slice(&bytes),
            },
            signal = terminal.signals.next(false) => {
                if let TerminalSignal::Exit(code) = signal {
                    return Err(Interrupt::Exit(code));
                }
            }
        }
    }
}

/// Write one frame (see [`unless_interrupted`]), then the keystrokes typed
/// while it was blocked, as input. `Ok(Err)`: a write failed.
pub(crate) async fn send_frame<W: AsyncWriteExt + Unpin>(
    wr: &mut W,
    tag: u8,
    payload: &[u8],
    terminal: &mut Terminal,
) -> std::result::Result<std::io::Result<()>, Interrupt> {
    let mut typed = Vec::new();
    let mut result =
        unless_interrupted(write_frame(wr, tag, payload), terminal, &mut typed).await?;
    while result.is_ok() && !typed.is_empty() {
        let bytes = std::mem::take(&mut typed);
        result = unless_interrupted(write_frame(wr, C_INPUT, &bytes), terminal, &mut typed).await?;
    }
    Ok(result)
}

/// Write one frame only as far as it goes without waiting: best effort on
/// the way out of an attach, which must not block on a session that does
/// not read its input. The connection is dropped right after.
pub(crate) async fn write_frame_now<W: AsyncWriteExt + Unpin>(wr: &mut W, tag: u8, payload: &[u8]) {
    let write = write_frame(wr, tag, payload);
    tokio::pin!(write);
    let _ = std::future::poll_fn(|cx| {
        std::task::Poll::Ready(std::future::Future::poll(write.as_mut(), cx))
    })
    .await;
}

/// Exit codes for a process ended by a signal: what a shell reports for a
/// process killed by it (128 + signal number).
pub(crate) const SIGNAL_EXIT_BASE: i32 = 128;

/// Exit code when stdout's reader went away: what a shell reports for a
/// process killed by SIGPIPE (128 + 13).
pub(crate) const STDOUT_CLOSED_EXIT: i32 = 141;

/// Whether writing session output failed because stdout's reader is gone
/// (the attach client catches SIGPIPE, so the write fails with EPIPE). The
/// client then stops with [`STDOUT_CLOSED_EXIT`], leaving the session
/// running.
pub(crate) fn stdout_gone(result: std::io::Result<()>) -> bool {
    matches!(result, Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe)
}

/// The cleanup written after detaching (or the worker vanishing, or a signal
/// killing the program): the wrapped program never reset the terminal modes
/// it had enabled, so the shell we return to would be left in alt-screen /
/// mouse / bracketed-paste / enhanced-keyboard mode. Best effort, like tmux
/// on detach; harmless if the program hadn't enabled these. Exit alt screens;
/// show cursor; disable mouse (1000/1002/1003/1006/1015); disable bracketed
/// paste (2004) and focus reporting (1004); pop the kitty keyboard protocol
/// stack; reset SGR; carriage return.
pub(crate) const TERMINAL_CLEANUP: &[u8] = b"\x1b[?1049l\x1b[?25h\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1015l\x1b[?2004l\x1b[?1004l\x1b[<u\x1b[0m\r";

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
    // The spill socket: bound by a worker whose sockets directory is on a
    // full disk.
    let paths: Vec<_> = std::iter::once(bs.control_socket_path(id))
        .chain(bs.spill_control_socket_path(id))
        .chain([bs.legacy_control_socket_path(id)])
        .collect();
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
    if session::is_worker_alive(&meta) {
        return None;
    }
    // The worker writes its terminal state before it exits; read the status
    // again so a worker that just finished is not reported as dead.
    match session::read_status(bs, id).await {
        Ok(status) if status.state.is_terminal() => Some(Connection::Finished),
        _ => Some(Connection::SupervisorGone),
    }
}

/// Write the attach hello line to a worker.
async fn write_hello(stream: &mut UnixStream, hello: &[u8]) -> std::io::Result<()> {
    stream.write_all(hello).await?;
    stream.flush().await
}

/// The worker closed the attach before the handshake completed, so nothing
/// was sent yet: a finished session replays its log and reports its exit
/// code, as if it had finished before the connect.
async fn closed_during_handshake(bs: &Babysit, id: &str, since: Option<u64>) -> Result<i32> {
    if session_finished(bs, id).await {
        return fallback_finished(bs, id, since).await;
    }
    Err(closed_before_ready(id))
}

pub(crate) fn closed_before_ready(id: &str) -> anyhow::Error {
    anyhow!("session {id} closed the attach before it was ready")
}

pub(crate) async fn session_finished(bs: &Babysit, id: &str) -> bool {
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

/// The client's terminal side of an attach, shared by the local
/// ([`attach_stream`]) and the remote ([`crate::remote::attach_in`]) attach
/// loops, which differ only in how they reach the session:
///
/// - [`TerminalInput`]: stdin read on a thread, through the detach hotkey
///   filter only when stdin is a terminal;
/// - [`OutputSink`]: session output to stdout, without status queries and
///   with newline translation for a terminal in raw mode;
/// - [`TerminalSignals`]: window size changes, and SIGTERM and SIGHUP, which
///   end the attach through the normal path;
/// - raw mode while stdin is a terminal, and the terminal cleanup.
///
/// End an attach with [`Terminal::finish`]. Dropped without it (an error),
/// the terminal is cleaned up if session output was shown, since the program
/// may have left modes on; raw mode always ends on drop.
pub(crate) struct Terminal {
    pub(crate) input: TerminalInput,
    pub(crate) signals: TerminalSignals,
    pub(crate) output: OutputSink,
    finished: bool,
    // Last: raw mode ends after the cleanup in `drop` was written.
    _raw: Option<RawGuard>,
}

impl Terminal {
    /// Take over this process's terminal for an attach. The signal handlers
    /// are registered before raw mode is entered: from then on SIGTERM and
    /// SIGHUP are reported by [`TerminalSignals::next`], so every wait of an
    /// attach loop, including a write to the session
    /// ([`unless_interrupted`]), must also wait for them.
    pub(crate) fn enter() -> Result<Self> {
        let stdin_is_terminal = std::io::stdin().is_terminal();
        let stdout_is_terminal = std::io::stdout().is_terminal();
        let signals = TerminalSignals::register(stdout_is_terminal)?;
        // Raw mode only when stdin is a real terminal (skipped under
        // pipes/tests).
        let raw = if stdin_is_terminal {
            RawGuard::enter().ok()
        } else {
            None
        };
        // Blocking stdin lives on a std thread; it streams chunks to the
        // async side over a channel.
        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut input = std::io::stdin().lock();
            let mut buf = [0u8; 4096];
            loop {
                match input.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) if stdin_tx.send(buf[..n].to_vec()).is_err() => break,
                    Ok(_) => {}
                }
            }
        });
        let output = OutputSink::new(
            Box::new(std::io::stdout()),
            stdout_is_terminal,
            raw.is_some(),
        );
        Ok(Self {
            input: TerminalInput::new(stdin_rx, stdin_is_terminal),
            signals,
            output,
            finished: false,
            _raw: raw,
        })
    }

    /// A terminal for tests: input from `stdin`, output to `out`, no signal
    /// handlers, and raw mode only pretended (for newline translation).
    #[cfg(test)]
    pub(crate) fn for_test(
        stdin: mpsc::UnboundedReceiver<Vec<u8>>,
        stdin_is_terminal: bool,
        stdout_is_terminal: bool,
        out: Box<dyn std::io::Write + Send>,
    ) -> Self {
        Self {
            input: TerminalInput::new(stdin, stdin_is_terminal),
            signals: TerminalSignals::none(),
            output: OutputSink::new(out, stdout_is_terminal, stdin_is_terminal),
            finished: false,
            _raw: None,
        }
    }

    pub(crate) fn stdin_is_terminal(&self) -> bool {
        self.input.is_terminal()
    }

    pub(crate) fn stdout_is_terminal(&self) -> bool {
        self.output.terminal
    }

    /// The size to give the session: the terminal's when the client renders
    /// to one (stdout is a terminal), else `(0, 0)`, which the worker takes
    /// as no size. A pipe client must not resize a session that a terminal
    /// may be showing.
    pub(crate) fn size(&self) -> (u16, u16) {
        if !self.stdout_is_terminal() {
            return (0, 0);
        }
        crossterm::terminal::size()
            .ok()
            .filter(|&(cols, rows)| cols > 0 && rows > 0)
            .unwrap_or((0, 0))
    }

    /// End the attach: write the terminal cleanup when `restore` (the
    /// program may still hold terminal modes: it was left running or a
    /// signal killed it) and stdout is a terminal.
    pub(crate) fn finish(&mut self, restore: bool) {
        if restore {
            self.output.restore_modes();
        }
        self.finished = true;
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if !self.finished && self.output.shown {
            self.output.restore_modes();
        }
    }
}

/// Session output on its way to stdout.
pub(crate) struct OutputSink {
    out: Box<dyn std::io::Write + Send>,
    /// stdout is a terminal. Piped stdout gets the session's bytes unchanged
    /// and nothing else (no cleanup sequences).
    terminal: bool,
    /// stdin is in raw mode.
    raw: bool,
    /// The terminal must not answer the session's status queries: the worker
    /// answers them for a PTY session, and a pipe session has no terminal to
    /// ask (see `termquery`).
    queries: Option<QueryScanner>,
    /// See [`OutputSink::set_session_tty`].
    translate_newlines: bool,
    /// Session output reached the terminal.
    shown: bool,
}

impl OutputSink {
    fn new(out: Box<dyn std::io::Write + Send>, terminal: bool, raw: bool) -> Self {
        Self {
            out,
            terminal,
            raw,
            queries: terminal.then(QueryScanner::default),
            translate_newlines: false,
            shown: false,
        }
    }

    /// Whether the session runs in a PTY. A `--no-tty` session's output has
    /// bare `\n` line ends. In raw mode the terminal no longer turns them
    /// into `\r\n` (output processing is off), so they are translated as a
    /// PTY would have, like the worker does for its virtual screen.
    pub(crate) fn set_session_tty(&mut self, tty: bool) {
        self.translate_newlines = self.raw && self.terminal && !tty;
    }

    /// The output stream starts over (a replay after a reconnect): forget a
    /// query prefix held back from the previous stream.
    pub(crate) fn restart(&mut self) {
        self.queries = self.terminal.then(QueryScanner::default);
    }

    /// What `bytes` of session output look like on stdout.
    fn filter<'a>(&mut self, bytes: &'a [u8]) -> std::borrow::Cow<'a, [u8]> {
        use std::borrow::Cow;
        let bytes = match self.queries.as_mut() {
            Some(queries) => Cow::Owned(queries.strip(bytes)),
            None => Cow::Borrowed(bytes),
        };
        if self.translate_newlines && bytes.contains(&b'\n') {
            Cow::Owned(crate::render::onlcr(&bytes).into_owned())
        } else {
            bytes
        }
    }

    /// Write session output (see [`stdout_gone`] for the error that ends
    /// an attach).
    pub(crate) fn show(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let bytes = self.filter(bytes);
        if bytes.is_empty() {
            return Ok(());
        }
        self.shown = true;
        std::io::Write::write_all(&mut self.out, &bytes)?;
        std::io::Write::flush(&mut self.out)
    }

    /// Write babysit's own display (not session output), best effort.
    pub(crate) fn display(&mut self, text: &[u8]) {
        let _ = std::io::Write::write_all(&mut self.out, text);
        let _ = std::io::Write::flush(&mut self.out);
    }

    /// Write [`TERMINAL_CLEANUP`], only to a terminal.
    fn restore_modes(&mut self) {
        if self.terminal {
            self.display(TERMINAL_CLEANUP);
        }
    }
}

/// What the attach client read from stdin, after the input policy.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InputEvent {
    /// Bytes to forward; empty while the filter holds a first detach press
    /// or an escape prefix back.
    Data(Vec<u8>),
    /// The detach hotkey: forward these bytes, then detach.
    Detach(Vec<u8>),
    /// stdin reached EOF: forward these held-back bytes (a first Ctrl-\ or
    /// an escape prefix is input too) before ending the input.
    End(Vec<u8>),
}

/// stdin of an attach client. A terminal's input goes through
/// [`DetachFilter`], which carries a first Ctrl-\ and partial enhanced-key
/// escape sequences across reads; a short timeout keeps a lone Escape
/// responsive. Piped stdin is data, forwarded byte for byte: the hotkey and
/// escape handling would swallow or regroup it.
pub(crate) struct TerminalInput {
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
    filter: Option<DetachFilter>,
    /// stdin has not reached EOF yet.
    open: bool,
    escape_deadline: std::pin::Pin<Box<tokio::time::Sleep>>,
}

impl TerminalInput {
    pub(crate) fn new(rx: mpsc::UnboundedReceiver<Vec<u8>>, terminal: bool) -> Self {
        Self {
            rx,
            filter: terminal.then(DetachFilter::default),
            open: true,
            escape_deadline: Box::pin(tokio::time::sleep(Duration::from_secs(24 * 60 * 60))),
        }
    }

    pub(crate) fn is_terminal(&self) -> bool {
        self.filter.is_some()
    }

    /// The next input event. Never ready again after [`InputEvent::End`]
    /// (a closed channel would always be ready). Cancel-safe.
    pub(crate) async fn next(&mut self) -> InputEvent {
        let partial = self
            .filter
            .as_ref()
            .is_some_and(DetachFilter::has_partial_escape);
        tokio::select! {
            chunk = self.rx.recv(), if self.open => match (chunk, self.filter.as_mut()) {
                (Some(bytes), None) => InputEvent::Data(bytes),
                (Some(bytes), Some(filter)) => {
                    let (forward, detach) = filter.push(&bytes);
                    if detach {
                        return InputEvent::Detach(forward);
                    }
                    if filter.has_partial_escape() {
                        self.escape_deadline
                            .as_mut()
                            .reset(tokio::time::Instant::now() + ESCAPE_SEQUENCE_TIMEOUT);
                    }
                    InputEvent::Data(forward)
                }
                (None, filter) => {
                    self.open = false;
                    InputEvent::End(filter.map(DetachFilter::flush_partial_escape).unwrap_or_default())
                }
            },
            _ = self.escape_deadline.as_mut(), if partial => {
                InputEvent::Data(self.filter.as_mut().map(DetachFilter::flush_partial_escape).unwrap_or_default())
            },
            else => std::future::pending().await,
        }
    }

    /// Drop a terminal's input queued so far (typed while no connection was
    /// ready); true if it held the detach hotkey. Piped input stays queued.
    pub(crate) fn discard_queued(&mut self) -> bool {
        let Some(filter) = self.filter.as_mut() else {
            return false;
        };
        while let Ok(bytes) = self.rx.try_recv() {
            if filter.push(&bytes).1 {
                return true;
            }
        }
        false
    }

    /// Forget a held-back first detach press or escape prefix.
    pub(crate) fn discard_pending(&mut self) {
        if let Some(filter) = self.filter.as_mut() {
            filter.discard_pending();
        }
    }
}

/// A signal for an attach client.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TerminalSignal {
    /// The terminal's new size (only when stdout is a terminal).
    Resize(u16, u16),
    /// SIGTERM or SIGHUP: end with this exit code (the shell's 128 +
    /// signal), cleaning up the terminal.
    Exit(i32),
}

pub(crate) struct TerminalSignals {
    /// SIGWINCH, SIGTERM and SIGHUP; none in tests.
    streams: Option<[tokio::signal::unix::Signal; 3]>,
    /// Exit codes standing in for SIGTERM and SIGHUP in tests.
    #[cfg(test)]
    injected: Option<mpsc::UnboundedReceiver<i32>>,
    /// stdout is a terminal, so its size is the session's.
    stdout_is_terminal: bool,
}

impl TerminalSignals {
    fn register(stdout_is_terminal: bool) -> Result<Self> {
        Ok(Self {
            streams: Some([
                signal(SignalKind::window_change())?,
                signal(SignalKind::terminate())?,
                signal(SignalKind::hangup())?,
            ]),
            #[cfg(test)]
            injected: None,
            stdout_is_terminal,
        })
    }

    #[cfg(test)]
    pub(crate) fn none() -> Self {
        Self {
            streams: None,
            injected: None,
            stdout_is_terminal: false,
        }
    }

    /// Signals for tests: each exit code sent is reported as
    /// [`TerminalSignal::Exit`].
    #[cfg(test)]
    pub(crate) fn injected() -> (mpsc::UnboundedSender<i32>, Self) {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut signals = Self::none();
        signals.injected = Some(rx);
        (tx, signals)
    }

    /// The next signal. Size changes are reported only with `resize` (a
    /// change before then stays pending) and only when stdout is a
    /// terminal. Cancel-safe.
    pub(crate) async fn next(&mut self, resize: bool) -> TerminalSignal {
        let Some([winch, term, hup]) = self.streams.as_mut() else {
            #[cfg(test)]
            if let Some(injected) = self.injected.as_mut()
                && let Some(code) = injected.recv().await
            {
                return TerminalSignal::Exit(code);
            }
            return std::future::pending().await;
        };
        loop {
            tokio::select! {
                _ = winch.recv(), if resize => {
                    if self.stdout_is_terminal
                        && let Ok((cols, rows)) = crossterm::terminal::size()
                    {
                        return TerminalSignal::Resize(cols, rows);
                    }
                }
                _ = term.recv() => {
                    return TerminalSignal::Exit(SIGNAL_EXIT_BASE + SignalKind::terminate().as_raw_value());
                }
                _ = hup.recv() => {
                    return TerminalSignal::Exit(SIGNAL_EXIT_BASE + SignalKind::hangup().as_raw_value());
                }
            }
        }
    }
}

/// A `Write` into a shared buffer, standing in for stdout in tests.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct SharedOutput(pub(crate) std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

#[cfg(test)]
impl SharedOutput {
    pub(crate) fn bytes(&self) -> Vec<u8> {
        self.0.lock().unwrap().clone()
    }
}

#[cfg(test)]
impl std::io::Write for SharedOutput {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod terminal_tests {
    use super::*;
    use tokio::io::AsyncBufReadExt;

    #[test]
    fn terminal_output_drops_status_queries_and_translates_pipe_line_ends() {
        let out = SharedOutput::default();
        let mut sink = OutputSink::new(Box::new(out.clone()), true, true);
        sink.set_session_tty(false);
        sink.show(b"a\x1b[").unwrap();
        sink.show(b"6nb\n").unwrap();
        assert_eq!(out.bytes(), b"ab\r\n");

        // A PTY session's line ends are its own.
        let out = SharedOutput::default();
        let mut sink = OutputSink::new(Box::new(out.clone()), true, true);
        sink.set_session_tty(true);
        sink.show(b"a\x1b[5n\n").unwrap();
        assert_eq!(out.bytes(), b"a\n");

        // Piped stdout gets the bytes unchanged, and no cleanup.
        let out = SharedOutput::default();
        let mut sink = OutputSink::new(Box::new(out.clone()), false, true);
        sink.set_session_tty(false);
        sink.show(b"a\x1b[6n\n").unwrap();
        sink.restore_modes();
        assert_eq!(out.bytes(), b"a\x1b[6n\n");
    }

    #[test]
    fn a_restarted_stream_forgets_a_held_query_prefix() {
        let out = SharedOutput::default();
        let mut sink = OutputSink::new(Box::new(out.clone()), true, false);
        sink.show(b"a\x1b[").unwrap();
        sink.restart();
        sink.show(b"6nb").unwrap();
        assert_eq!(out.bytes(), b"a6nb");
    }

    /// Piped stdin is data: a doubled Ctrl-\ is no detach, and nothing is
    /// held back at its end.
    #[tokio::test]
    async fn piped_input_is_forwarded_unchanged() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut input = TerminalInput::new(rx, false);
        tx.send(vec![b'a', DETACH_KEY, DETACH_KEY, b'b']).unwrap();
        tx.send(vec![0x1b, DETACH_KEY]).unwrap();
        drop(tx);
        assert_eq!(
            input.next().await,
            InputEvent::Data(vec![b'a', DETACH_KEY, DETACH_KEY, b'b'])
        );
        assert_eq!(input.next().await, InputEvent::Data(vec![0x1b, DETACH_KEY]));
        assert_eq!(input.next().await, InputEvent::End(vec![]));
        // Never ready again.
        let again = tokio::time::timeout(Duration::from_millis(50), input.next()).await;
        assert!(again.is_err());
    }

    /// A terminal's input goes through the detach filter; what it holds back
    /// is flushed at the end of input and after the escape timeout.
    #[tokio::test]
    async fn terminal_input_detaches_and_flushes_held_bytes() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut input = TerminalInput::new(rx, true);
        tx.send(vec![b'a', DETACH_KEY, DETACH_KEY]).unwrap();
        assert_eq!(input.next().await, InputEvent::Detach(vec![b'a']));

        let (tx, rx) = mpsc::unbounded_channel();
        let mut input = TerminalInput::new(rx, true);
        tx.send(vec![0x1b]).unwrap();
        assert_eq!(input.next().await, InputEvent::Data(vec![]));
        assert_eq!(input.next().await, InputEvent::Data(vec![0x1b]));
        tx.send(vec![b'a', DETACH_KEY]).unwrap();
        assert_eq!(input.next().await, InputEvent::Data(vec![b'a']));
        drop(tx);
        assert_eq!(input.next().await, InputEvent::End(vec![DETACH_KEY]));
    }

    fn test_babysit() -> (Babysit, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "babysit-attach-test-{}-{}",
            std::process::id(),
            crate::session::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        (Babysit::new(&dir), dir)
    }

    /// Serve one attach on `server`: the hello, then `frames`.
    fn fake_worker(
        server: UnixStream,
        frames: Vec<(u8, Vec<u8>)>,
    ) -> tokio::task::JoinHandle<serde_json::Value> {
        tokio::spawn(async move {
            let mut server = tokio::io::BufReader::new(server);
            let mut hello = String::new();
            server.read_line(&mut hello).await.unwrap();
            let mut server = server.into_inner();
            for (tag, payload) in frames {
                write_frame(&mut server, tag, &payload).await.unwrap();
            }
            serde_json::from_str(&hello).unwrap()
        })
    }

    /// An error after output was shown cleans up the terminal (the program
    /// may have left modes on); before any output it writes nothing.
    #[tokio::test]
    async fn an_error_after_output_cleans_up_the_terminal() {
        let (bs, dir) = test_babysit();
        for (frames, expected) in [
            (
                vec![
                    (S_READY, vec![]),
                    (S_OUTPUT, b"\x1b[?1049hx".to_vec()),
                    (S_ERROR, b"lagged".to_vec()),
                ],
                [&b"\x1b[?1049hx"[..], TERMINAL_CLEANUP].concat(),
            ),
            (
                vec![(S_READY, vec![]), (S_ERROR, b"lagged".to_vec())],
                vec![],
            ),
        ] {
            let (client, server) = UnixStream::pair().unwrap();
            let worker = fake_worker(server, frames);
            let (_tx, rx) = mpsc::unbounded_channel();
            let out = SharedOutput::default();
            let mut terminal = Terminal::for_test(rx, false, true, Box::new(out.clone()));
            let error = attach_stream(&bs, "s1", None, false, client, &mut terminal)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("lagged"), "{error}");
            drop(terminal);
            worker.await.unwrap();
            assert_eq!(out.bytes(), expected);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// SIGTERM ends an attach whose input write is blocked (the session does
    /// not read its input), with the terminal cleanup; so does the detach
    /// hotkey.
    #[tokio::test]
    async fn an_attach_blocked_on_input_still_ends() {
        let (bs, dir) = test_babysit();
        for interactive in [false, true] {
            let (client, server) = UnixStream::pair().unwrap();
            // Ready, then never read the input.
            let worker = tokio::spawn(async move {
                let mut server = tokio::io::BufReader::new(server);
                let mut hello = String::new();
                server.read_line(&mut hello).await.unwrap();
                write_frame(server.get_mut(), S_READY, &[]).await.unwrap();
                std::future::pending::<()>().await;
                drop(server);
            });
            let (tx, rx) = mpsc::unbounded_channel();
            let out = SharedOutput::default();
            let mut terminal = Terminal::for_test(rx, interactive, true, Box::new(out.clone()));
            let (signal, signals) = TerminalSignals::injected();
            terminal.signals = signals;
            let stdin = tx.clone();
            let typist = tokio::spawn(async move {
                // More than the socket buffers hold; then interrupt the
                // blocked write.
                stdin.send(vec![b'x'; 4 << 20]).unwrap();
                tokio::time::sleep(Duration::from_millis(200)).await;
                if interactive {
                    stdin.send(vec![DETACH_KEY, DETACH_KEY]).unwrap();
                } else {
                    signal.send(143).unwrap();
                }
                std::future::pending::<()>().await;
                drop((stdin, signal));
            });
            let attach = attach_stream(&bs, "s1", None, false, client, &mut terminal);
            let code = tokio::time::timeout(Duration::from_secs(30), attach)
                .await
                .expect("the attach hung")
                .unwrap();
            assert_eq!(code, if interactive { 0 } else { 143 });
            drop(terminal);
            assert_eq!(out.bytes(), TERMINAL_CLEANUP);
            worker.abort();
            typist.abort();
            drop(tx);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A client that does not render to a terminal gives the session no
    /// size; a normal exit writes no cleanup.
    #[tokio::test]
    async fn a_pipe_client_sends_no_size() {
        let (bs, dir) = test_babysit();
        let (client, server) = UnixStream::pair().unwrap();
        let worker = fake_worker(
            server,
            vec![(S_READY, vec![]), (S_EXIT, exit_payload(None))],
        );
        let (_tx, rx) = mpsc::unbounded_channel();
        let out = SharedOutput::default();
        let mut terminal = Terminal::for_test(rx, false, false, Box::new(out.clone()));
        let code = attach_stream(&bs, "s1", Some(5), false, client, &mut terminal)
            .await
            .unwrap();
        assert_eq!(code, 130);
        let hello = worker.await.unwrap();
        assert_eq!(
            (hello["cols"].as_u64(), hello["rows"].as_u64()),
            (Some(0), Some(0))
        );
        assert_eq!(hello["since"], 5);
        drop(terminal);
        assert!(out.bytes().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A worker that closes the connection before it reads the hello (its
    /// command exited at once) fails the hello write. That is a close during
    /// the handshake: a finished session reports its recorded exit code, any
    /// other session a clear error, never a bare "Broken pipe".
    #[tokio::test]
    async fn a_worker_that_closes_before_the_hello_is_a_handshake_close() {
        let (bs, dir) = test_babysit();
        std::fs::create_dir_all(bs.session_dir("done")).unwrap();
        session::write_status(
            &bs,
            "done",
            &Status {
                state: State::Exited,
                child_pid: None,
                exit_code: Some(7),
                last_change: chrono::Utc::now(),
            },
        )
        .await
        .unwrap();
        for (id, expected) in [
            ("done", Ok(7)),
            ("gone", Err("closed the attach before it was ready")),
        ] {
            let (client, server) = UnixStream::pair().unwrap();
            drop(server);
            let (_tx, rx) = mpsc::unbounded_channel();
            let out = SharedOutput::default();
            let mut terminal = Terminal::for_test(rx, false, true, Box::new(out.clone()));
            let attach = attach_stream(&bs, id, None, false, client, &mut terminal);
            let result = tokio::time::timeout(Duration::from_secs(30), attach)
                .await
                .expect("the attach hung");
            match (result, expected) {
                (Ok(code), Ok(expected)) => assert_eq!(code, expected),
                (Err(error), Err(expected)) => {
                    assert!(error.to_string().contains(expected), "{error:#}");
                }
                (result, _) => panic!("{id}: unexpected {result:?}"),
            }
            drop(terminal);
            assert!(out.bytes().is_empty());
        }
        let _ = std::fs::remove_dir_all(&dir);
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
