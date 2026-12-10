//! The exec protocol: the `__tailnet-exec` helper (client) asks a remote
//! `babysit serve` (server) to run `babysit <args>` and relays stdio, exit
//! code, and connection loss with ssh-like semantics.

use super::frame::{
    self, ERROR, EXIT, ExecHeader, Frame, PING, PROTOCOL_VERSION, STDERR, STDIN, STDIN_EOF, STDOUT,
};
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::Instant;

/// Exit code for any transport failure, like ssh.
pub const TRANSPORT_FAILURE: i32 = 255;

/// Keepalive timing. Matches the ssh options babysit uses
/// (ServerAliveInterval=3, ServerAliveCountMax=2) closely enough that attach
/// reconnects behave the same over both transports.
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

/// Spawn a task that reads frames into a channel. The channel closes when the
/// stream ends or fails (cancel-safe consumption from `select!`).
fn spawn_frame_reader<R>(mut reader: R) -> mpsc::Receiver<Frame>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(async move {
        while let Ok(Some(frame)) = frame::read_frame(&mut reader).await {
            if tx.send(frame).await.is_err() {
                break;
            }
        }
    });
    rx
}

/// Spawn the single owner of the write half. Dropping every sender flushes the
/// queue and shuts the writer down.
fn spawn_frame_writer<W>(
    mut writer: W,
) -> (mpsc::UnboundedSender<Frame>, tokio::task::JoinHandle<()>)
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<Frame>();
    let task = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if frame::write_frame(&mut writer, &frame).await.is_err() {
                return;
            }
        }
        let _ = writer.shutdown().await;
    });
    (tx, task)
}

/// Forward a byte stream as frames of `kind`.
async fn pump<R: AsyncRead + Unpin>(mut reader: R, kind: u8, tx: mpsc::UnboundedSender<Frame>) {
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                if tx.send(Frame::new(kind, buf[..n].to_vec())).is_err() {
                    return;
                }
            }
        }
    }
}

/// Send an ERROR frame and close, for requests refused before running anything.
pub async fn refuse<S>(stream: S, message: &str)
where
    S: AsyncWrite + Unpin,
{
    let mut stream = stream;
    let _ = frame::write_frame(&mut stream, &Frame::new(ERROR, message.as_bytes().to_vec())).await;
    let _ = stream.shutdown().await;
}

/// Server side: read the header, run `<exe> <args>`, relay until it exits or
/// the connection is lost (then the process group gets SIGHUP, and SIGKILL
/// two seconds later, like sshd).
pub async fn serve<S>(stream: S, exe: &Path, keepalive: Keepalive) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut read_half, write_half) = tokio::io::split(stream);
    let header = tokio::time::timeout(keepalive.timeout, frame::read_line(&mut read_half))
        .await
        .context("timed out waiting for the exec header")??
        .context("connection closed before the exec header")?;
    let (out, writer) = spawn_frame_writer(write_half);
    let header: ExecHeader = match serde_json::from_str(&header) {
        Ok(header) => header,
        Err(error) => {
            let _ = out.send(Frame::new(ERROR, format!("invalid exec header: {error}")));
            drop(out);
            let _ = writer.await;
            bail!("invalid exec header: {error}");
        }
    };
    if header.version != PROTOCOL_VERSION {
        let message = format!(
            "remote babysit speaks tailnet protocol {PROTOCOL_VERSION}, client sent {}; upgrade babysit on both hosts",
            header.version
        );
        let _ = out.send(Frame::new(ERROR, message.clone()));
        drop(out);
        let _ = writer.await;
        bail!(message);
    }

    let mut command = Command::new(exe);
    command
        .args(&header.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(false);
    match header.term.as_deref().filter(|term| !term.is_empty()) {
        Some(term) => command.env("TERM", term),
        None => command.env_remove("TERM"),
    };
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = out.send(Frame::new(
                ERROR,
                format!("starting remote babysit: {error}"),
            ));
            drop(out);
            let _ = writer.await;
            return Err(error).context("starting remote babysit");
        }
    };
    let pgid = child.id().map(|pid| nix::unistd::Pid::from_raw(pid as i32));

    let stdout = tokio::spawn(pump(child.stdout.take().unwrap(), STDOUT, out.clone()));
    let stderr = tokio::spawn(pump(child.stderr.take().unwrap(), STDERR, out.clone()));
    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let mut child_stdin = child.stdin.take().unwrap();
    tokio::spawn(async move {
        while let Some(bytes) = stdin_rx.recv().await {
            if child_stdin.write_all(&bytes).await.is_err() {
                return;
            }
        }
        // Sender dropped (STDIN_EOF or connection end): close the pipe.
    });
    let mut stdin_tx = Some(stdin_tx);

    let done = async move {
        let status = child.wait().await;
        let _ = stdout.await;
        let _ = stderr.await;
        status
    };
    tokio::pin!(done);

    let mut incoming = spawn_frame_reader(read_half);
    let mut ticker = tokio::time::interval(keepalive.interval);
    let mut last_seen = Instant::now();
    loop {
        tokio::select! {
            status = &mut done => {
                let code = match status {
                    Ok(status) => exit_code(status),
                    Err(_) => TRANSPORT_FAILURE,
                };
                let _ = out.send(Frame::exit(code));
                drop(out);
                let _ = writer.await;
                return Ok(());
            }
            frame = incoming.recv() => match frame {
                Some(frame) => {
                    last_seen = Instant::now();
                    match frame.kind {
                        STDIN => {
                            if let Some(tx) = &stdin_tx {
                                let _ = tx.send(frame.payload);
                            }
                        }
                        STDIN_EOF => stdin_tx = None,
                        _ => {}
                    }
                }
                None => {
                    hang_up(pgid).await;
                    bail!("client disconnected before the command exited");
                }
            },
            _ = ticker.tick() => {
                if last_seen.elapsed() > keepalive.timeout {
                    hang_up(pgid).await;
                    bail!("client keepalive timed out");
                }
                let _ = out.send(Frame::new(PING, Vec::new()));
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

async fn hang_up(pgid: Option<nix::unistd::Pid>) {
    use nix::sys::signal::{Signal, killpg};
    let Some(pgid) = pgid else { return };
    if killpg(pgid, Signal::SIGHUP).is_err() {
        return;
    }
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let _ = killpg(pgid, Signal::SIGKILL);
    });
}

/// Client side: send the header, relay stdio, and return the remote exit code
/// (or [`TRANSPORT_FAILURE`] when the connection fails or the server refuses).
pub async fn client<S, I, O, E>(
    stream: S,
    header: &ExecHeader,
    stdin: I,
    mut stdout: O,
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
    let (out, _writer) = spawn_frame_writer(write_half);
    let stdin_out = out.clone();
    tokio::spawn(async move {
        pump(stdin, STDIN, stdin_out.clone()).await;
        let _ = stdin_out.send(Frame::new(STDIN_EOF, Vec::new()));
    });

    let mut incoming = spawn_frame_reader(read_half);
    let mut ticker = tokio::time::interval(keepalive.interval);
    let mut last_seen = Instant::now();
    loop {
        tokio::select! {
            frame = incoming.recv() => {
                let Some(frame) = frame else {
                    report(&mut stderr, "connection to the remote babysit was lost").await;
                    return TRANSPORT_FAILURE;
                };
                last_seen = Instant::now();
                match frame.kind {
                    STDOUT => {
                        if stdout.write_all(&frame.payload).await.is_err() {
                            return TRANSPORT_FAILURE;
                        }
                        let _ = stdout.flush().await;
                    }
                    STDERR => {
                        let _ = stderr.write_all(&frame.payload).await;
                        let _ = stderr.flush().await;
                    }
                    EXIT => return frame.exit_code().unwrap_or(TRANSPORT_FAILURE),
                    ERROR => {
                        report(&mut stderr, &String::from_utf8_lossy(&frame.payload)).await;
                        return TRANSPORT_FAILURE;
                    }
                    _ => {}
                }
            }
            _ = ticker.tick() => {
                if last_seen.elapsed() > keepalive.timeout {
                    report(&mut stderr, "remote babysit stopped responding").await;
                    return TRANSPORT_FAILURE;
                }
                let _ = out.send(Frame::new(PING, Vec::new()));
            }
        }
    }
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
    use std::path::PathBuf;
    use tokio::net::UnixStream;

    fn header(script: &str) -> ExecHeader {
        ExecHeader {
            version: PROTOCOL_VERSION,
            args: vec!["-c".into(), script.into()],
            term: Some("xterm-test".into()),
        }
    }

    async fn run(script: &str, stdin: &'static [u8]) -> (i32, Vec<u8>, Vec<u8>) {
        let (server, client_end) = UnixStream::pair().unwrap();
        let server = tokio::spawn(async move {
            serve(server, &PathBuf::from("/bin/sh"), Keepalive::default()).await
        });
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = client(
            client_end,
            &header(script),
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
        let (code, out, err) = run("cat; echo \"$TERM\"; echo oops >&2; exit 7", b"in\n").await;
        assert_eq!(code, 7);
        assert_eq!(out, b"in\nxterm-test\n");
        assert_eq!(err, b"oops\n");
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
            tokio::io::empty(),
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
            tokio::io::empty(),
            Vec::new(),
            &mut err,
            fast,
        )
        .await;
        assert_eq!(code, TRANSPORT_FAILURE);
        assert!(String::from_utf8_lossy(&err).contains("stopped responding"));
        drop(silent);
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
