use crate::attach::{
    self, C_END_INPUT, C_INPUT, C_RESIZE, InputEvent, Interrupt, OutputSink, S_DETACHED, S_ERROR,
    S_EXIT, S_OUTPUT, S_OUTPUT_OFFSET, S_READY, Terminal, TerminalInput, TerminalSignal,
    TerminalSignals,
};
use crate::control::Request;
use crate::pane::ExitInfo;
use crate::paths::Babysit;
use crate::session::{self, State};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub const REMOTE_PROTOCOL: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
pub struct RemoteInfo {
    pub protocol: u32,
    pub version: String,
    /// The host's label (`babysit host-label`); absent without one, and from
    /// a babysit older than 0.40.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The host's description (`babysit host-description`); absent without
    /// one, and from a babysit older than 0.41.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl RemoteInfo {
    /// This host's info, as `__remote-info` reports it.
    pub fn local(bs: &Babysit) -> Self {
        use crate::host::{Field, read};
        Self {
            protocol: REMOTE_PROTOCOL,
            version: env!("CARGO_PKG_VERSION").into(),
            label: read(bs, Field::Label),
            description: read(bs, Field::Description),
        }
    }
}

pub fn print_info() -> Result<()> {
    // Without a home there is no label or description, but the check still
    // answers.
    let info = match Babysit::from_home() {
        Ok(bs) => RemoteInfo::local(&bs),
        Err(_) => RemoteInfo {
            protocol: REMOTE_PROTOCOL,
            version: env!("CARGO_PKG_VERSION").into(),
            label: None,
            description: None,
        },
    };
    println!("{}", serde_json::to_string(&info)?);
    Ok(())
}

/// Whether a remote babysit command gets this process's stdin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteStdin {
    /// Relay stdin to the remote command.
    Forward,
    /// Never read local stdin; the remote command sees EOF at once (`ssh -n`).
    /// Reading a terminal from a background process group stops the process
    /// with SIGTTIN, so a command that ignores its input must not touch it
    /// (`out=$(timeout 60 babysit --host H list --json)` in a shell).
    Closed,
}

/// Decide stdin forwarding from the remote babysit argv (the arguments after
/// `babysit` on the remote host). Every transport call goes through this, so
/// [`command_stdin`] is the one allowlist.
pub fn remote_stdin(args: &[String]) -> RemoteStdin {
    use clap::Parser;
    let argv = std::iter::once("babysit".to_string()).chain(args.iter().cloned());
    match crate::cli::Cli::try_parse_from(argv) {
        Ok(cli) => command_stdin(&cli.command),
        // Not a command this version knows: relay stdin, in case it reads it.
        Err(_) => RemoteStdin::Forward,
    }
}

/// The allowlist of babysit commands that read stdin when run on a remote
/// host. The match is exhaustive on purpose: a new command must decide.
pub fn command_stdin(command: &crate::cli::Command) -> RemoteStdin {
    use crate::cli::Command as C;
    use RemoteStdin::{Closed, Forward};
    match command {
        // Reads `{"sync":N}` requests line by line (nursery and pi-babysit
        // send them) and ends at stdin EOF.
        C::Events { .. } => Forward,
        // The attach bridge protocol: the attach request, then keystroke and
        // resize frames, all arrive on stdin.
        C::RemoteBridge { .. } => Forward,
        // Attaches the terminal and relays keystrokes. A local `attach --host`
        // talks to `__remote-bridge` instead, but the remote form reads stdin.
        C::Attach { .. } => Forward,
        // The uploaded file's bytes arrive on stdin.
        C::Put { .. } => Forward,
        // A foreground run attaches (as above); `--detach` (what a local
        // `run --host` sends to create the session) reads nothing.
        C::Run { detach, .. } => {
            if *detach {
                Closed
            } else {
                Forward
            }
        }
        // Read only their arguments and the session state; `send` and `key`
        // take their input from arguments, not stdin.
        C::RemoteInfo
        | C::HostInfo
        | C::MemoryGuard
        | C::List { .. }
        | C::Status { .. }
        | C::Log { .. }
        | C::Screenshot { .. }
        | C::Cat { .. }
        | C::Digest { .. }
        | C::Wait { .. }
        | C::Restart { .. }
        | C::Kill { .. }
        | C::Send { .. }
        | C::Key { .. }
        | C::Expect { .. }
        | C::WaitIdle { .. }
        | C::Resize { .. }
        | C::Flag { .. }
        | C::Unflag { .. }
        | C::Parent { .. }
        | C::Title { .. }
        | C::Activity { .. }
        | C::HostLabel { .. }
        | C::HostDescription { .. }
        | C::Detach { .. }
        | C::Prune { .. }
        | C::Upgrade => Closed,
        // Never routed with `--host` (see main.rs); listed so the match stays
        // exhaustive.
        C::TailnetExec { .. }
        | C::Hosts { .. }
        | C::Serve { .. }
        | C::Tailnet { .. }
        | C::Pi { .. }
        | C::Plugin { .. }
        | C::Claude { .. }
        | C::Config { .. } => Closed,
    }
}

/// Exit code of a remote call that failed in transport (as ssh's).
pub const TRANSPORT_FAILURE: i32 = 255;

/// How long [`capture`] waits for a remote call. The local serve answers a
/// dial within 28 seconds, so a call that cannot connect reports why first.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(30);

/// The tailnet name of a remote `host` (`ts://<name>` -> `<name>`), the only
/// remote form `--host` takes.
pub fn tailnet_name(host: &str) -> Result<&str> {
    let Some(name) = host.strip_prefix("ts://") else {
        bail!(
            "unknown host `{host}`: use `local` or `ts://<name>` (SSH hosts are no longer supported)"
        );
    };
    if name.is_empty() || name.contains('/') || name.starts_with('-') {
        bail!("tailnet host must be `ts://<name>`");
    }
    Ok(name)
}

/// Run `babysit <args>` on `host` in this process (see
/// [`crate::tailnet::serve::exec_remote`]): the remote exit code, or
/// [`TRANSPORT_FAILURE`] after a transport failure, reported on `stderr`. An
/// invalid host fails before anything is contacted.
async fn exec<I, O, E>(
    bs: &Babysit,
    host: &str,
    args: &[String],
    bulk: bool,
    stdin: Option<I>,
    stdout: O,
    stderr: E,
) -> Result<i32>
where
    I: tokio::io::AsyncRead + Unpin + Send + 'static,
    O: tokio::io::AsyncWrite + Unpin,
    E: tokio::io::AsyncWrite + Unpin,
{
    let name = tailnet_name(host)?;
    #[cfg(feature = "tailnet")]
    {
        Ok(
            crate::tailnet::serve::exec_remote(
                bs,
                name,
                args.to_vec(),
                bulk,
                stdin,
                stdout,
                stderr,
            )
            .await,
        )
    }
    #[cfg(not(feature = "tailnet"))]
    {
        let _ = (bs, name, args, bulk, stdin, stdout, stderr);
        bail!("`ts://` hosts need babysit built with the tailnet feature");
    }
}

/// What a remote call printed, and how it exited.
#[derive(Debug, Clone)]
pub struct RemoteOutput {
    /// The remote exit code, or [`TRANSPORT_FAILURE`].
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl RemoteOutput {
    pub fn success(&self) -> bool {
        self.code == 0
    }
}

impl From<std::process::Output> for RemoteOutput {
    /// A local process's output; a signal death counts as a transport
    /// failure, as nothing tells how far the command got.
    fn from(output: std::process::Output) -> Self {
        Self {
            code: output.status.code().unwrap_or(TRANSPORT_FAILURE),
            stdout: output.stdout,
            stderr: output.stderr,
        }
    }
}

pub async fn verify(bs: &Babysit, host: &str) -> Result<RemoteInfo> {
    let output = tokio::time::timeout(
        CAPTURE_TIMEOUT,
        capture_output(bs, host, &["__remote-info".into()], false),
    )
    .await
    .context("timed out checking remote babysit compatibility")??;
    if !output.success() {
        bail!(
            "remote compatibility check failed (exit {}): {}",
            output.code,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let info: RemoteInfo = serde_json::from_slice(&output.stdout)
        .context("remote babysit returned an invalid compatibility response")?;
    if info.protocol != REMOTE_PROTOCOL {
        bail!(
            "remote babysit protocol {} is incompatible with local protocol {}; upgrade babysit on the remote host",
            info.protocol,
            REMOTE_PROTOCOL
        );
    }
    Ok(info)
}

/// Run `babysit <args>` on `host` with this process's stdio: stdin only for
/// a command that reads it ([`remote_stdin`]). Returns the remote exit code,
/// or [`TRANSPORT_FAILURE`].
pub async fn proxy(bs: &Babysit, host: &str, args: &[String]) -> Result<i32> {
    let stdin = match remote_stdin(args) {
        RemoteStdin::Forward => Some(tokio::io::stdin()),
        RemoteStdin::Closed => None,
    };
    exec(
        bs,
        host,
        args,
        false,
        stdin,
        tokio::io::stdout(),
        tokio::io::stderr(),
    )
    .await
}

/// The remote session's current raw-log size (`status --json` `output_bytes`),
/// for `attach --from-now`.
pub async fn output_end(bs: &Babysit, host: &str, id: &str) -> Result<u64> {
    let args = vec![
        "status".into(),
        "--session".into(),
        id.into(),
        "--json".into(),
    ];
    let output = capture(bs, host, &args).await?;
    if !output.success() {
        bail!(
            "remote status failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).context("invalid remote status output")?;
    value["status"]["output_bytes"]
        .as_u64()
        .context("remote status has no output_bytes")
}

/// Run `babysit <args>` on `host` without stdin and collect its output,
/// giving up after 30 seconds (which ends the remote command too). Giving up
/// is a transport failure ([`TRANSPORT_FAILURE`], explained on `stderr`):
/// the remote command may have done its work, so a caller that changes
/// state treats it as an unknown outcome.
pub async fn capture(bs: &Babysit, host: &str, args: &[String]) -> Result<RemoteOutput> {
    within_capture_timeout(CAPTURE_TIMEOUT, capture_output(bs, host, args, false)).await
}

async fn within_capture_timeout(
    limit: Duration,
    call: impl std::future::Future<Output = Result<RemoteOutput>>,
) -> Result<RemoteOutput> {
    match tokio::time::timeout(limit, call).await {
        Ok(output) => output,
        Err(_) => Ok(RemoteOutput {
            code: TRANSPORT_FAILURE,
            stdout: Vec::new(),
            stderr: format!(
                "babysit: timed out waiting for remote babysit after {}s\n",
                limit.as_secs()
            )
            .into_bytes(),
        }),
    }
}

/// Run `babysit <args>` on `host` without stdin and collect its output, with
/// no time limit, for a call that moves many bytes (a `cat` block): it waits
/// for its turn among this machine's bulk connections.
pub async fn capture_bulk(bs: &Babysit, host: &str, args: &[String]) -> Result<RemoteOutput> {
    capture_output(bs, host, args, true).await
}

async fn capture_output(
    bs: &Babysit,
    host: &str,
    args: &[String],
    bulk: bool,
) -> Result<RemoteOutput> {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = exec(
        bs,
        host,
        args,
        bulk,
        None::<tokio::io::Empty>,
        &mut stdout,
        &mut stderr,
    )
    .await?;
    Ok(RemoteOutput {
        code,
        stdout,
        stderr,
    })
}

/// After an ambiguous create transport failure, query the caller-chosen ID for
/// a bounded period (at most [`CAPTURE_TIMEOUT`] in all). This never retries
/// `run`, so it cannot duplicate work.
pub async fn confirm_session(bs: &Babysit, host: &str, id: &str) -> Result<bool> {
    let args = vec![
        "status".into(),
        "--session".into(),
        id.into(),
        "--json".into(),
    ];
    let deadline = tokio::time::Instant::now() + CAPTURE_TIMEOUT;
    for attempt in 0..10 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let output =
            within_capture_timeout(remaining, capture_output(bs, host, &args, false)).await?;
        if output.success() {
            return Ok(true);
        }
        if attempt < 9 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    Ok(false)
}

/// Remove the global host selector while preserving every argument after the
/// wrapped command's `--` verbatim.
pub fn strip_host_args(raw: &[String]) -> Result<Vec<String>> {
    let mut result = Vec::with_capacity(raw.len());
    let mut index = 0;
    let mut after_separator = false;
    while index < raw.len() {
        let arg = &raw[index];
        if after_separator {
            result.push(arg.clone());
        } else if arg == "--" {
            after_separator = true;
            result.push(arg.clone());
        } else if arg == "--host" {
            index += 1;
            if index >= raw.len() {
                bail!("--host requires a value");
            }
        } else if arg.starts_with("--host=") {
            // omit
        } else {
            result.push(arg.clone());
        }
        index += 1;
    }
    Ok(result)
}

pub async fn bridge(bs: &Babysit, selected: Option<String>) -> Result<()> {
    let id = session::resolve(bs, selected).await?;
    let mut hello = String::new();
    let mut stdin = BufReader::new(tokio::io::stdin());
    stdin.read_line(&mut hello).await?;
    let request: Request = serde_json::from_str(hello.trim()).context("invalid attach request")?;
    let (since, protocol) = match request {
        Request::Attach {
            since, protocol, ..
        } => (since, protocol),
        _ => bail!("remote bridge accepts only attach requests"),
    };

    let connection = match attach::connect_session(bs, &id, attach::ATTACH_CONNECT_PATIENCE).await {
        Ok(attach::Connection::Connected(stream)) => Ok(Some(stream)),
        Ok(attach::Connection::Finished) => Ok(None),
        Ok(attach::Connection::SupervisorGone) => Err(attach::supervisor_gone(&id)),
        Err(error) => Err(error),
    };
    let connection = match connection {
        Ok(connection) => connection,
        Err(error) if protocol >= 1 => {
            let mut stdout = tokio::io::stdout();
            attach::write_frame(&mut stdout, S_ERROR, error.to_string().as_bytes()).await?;
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let tty = match session::read_tty(bs, &id).await {
        Ok(tty) => tty,
        Err(error) if protocol >= 1 => {
            let mut stdout = tokio::io::stdout();
            attach::write_frame(&mut stdout, S_ERROR, error.to_string().as_bytes()).await?;
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let ready_payload = [u8::from(tty)];

    let Some(mut socket) = connection else {
        return replay_finished(bs, &id, since, protocol, &ready_payload).await;
    };
    let first = match worker_handshake(&mut socket, hello.as_bytes(), protocol).await? {
        WorkerHandshake::Ready(first) => first,
        // Nothing was relayed yet: as in a local attach, a finished session
        // replays its log, and any other close is an error.
        WorkerHandshake::Closed => {
            if attach::session_finished(bs, &id).await {
                return replay_finished(bs, &id, since, protocol, &ready_payload).await;
            }
            let error = attach::closed_before_ready(&id);
            if protocol >= 1 {
                let mut stdout = tokio::io::stdout();
                attach::write_frame(&mut stdout, S_ERROR, error.to_string().as_bytes()).await?;
                return Ok(());
            }
            return Err(error);
        }
    };
    let (mut socket_rd, mut socket_wr) = socket.into_split();
    let mut stdout = tokio::io::stdout();
    if protocol >= 1 {
        attach::write_frame(&mut stdout, S_READY, &ready_payload).await?;
        if let Some((tag, payload)) = first
            && tag != S_READY
        {
            attach::write_frame(&mut stdout, tag, &payload).await?;
        }
    }
    let input = tokio::spawn(async move { tokio::io::copy(&mut stdin, &mut socket_wr).await });
    let output = tokio::io::copy(&mut socket_rd, &mut stdout).await;
    input.abort();
    output?;
    stdout.flush().await?;
    Ok(())
}

/// How the bridge's handshake with the worker ended.
enum WorkerHandshake {
    /// The worker read the hello. Protocol 1 carries the worker's first
    /// frame; protocol 0 reads none.
    Ready(Option<(u8, Vec<u8>)>),
    /// The worker closed the connection first: the hello write failed (a
    /// worker whose command exited at once may close before reading it), or
    /// the connection ended or failed before its first frame.
    Closed,
}

/// Send the hello line to the worker and, for protocol 1, wait for its first
/// frame. Readiness (which carries the tty flag) comes from the bridge, but
/// only once the worker has read the hello: the client starts sending input
/// on S_READY, and supervisors before 0.24.7 dropped input that arrived in
/// the same read as the hello. The worker's own S_READY (or, from a
/// pre-protocol worker, its first frame) marks that point. `read_frame`
/// reads exactly one frame, so the byte copy afterwards continues at a frame
/// boundary. Only the handshake timeout is an error.
async fn worker_handshake(
    socket: &mut tokio::net::UnixStream,
    hello: &[u8],
    protocol: u8,
) -> Result<WorkerHandshake> {
    let written = async {
        socket.write_all(hello).await?;
        socket.flush().await
    };
    if written.await.is_err() {
        return Ok(WorkerHandshake::Closed);
    }
    if protocol == 0 {
        return Ok(WorkerHandshake::Ready(None));
    }
    let first = tokio::time::timeout(
        attach::ATTACH_HANDSHAKE_TIMEOUT,
        attach::read_frame(&mut *socket),
    )
    .await
    .context("the session did not acknowledge the attach")?;
    Ok(match first {
        Ok(Some(frame)) => WorkerHandshake::Ready(Some(frame)),
        Ok(None) | Err(_) => WorkerHandshake::Closed,
    })
}

/// Answer an attach to a finished session: its log from `since` (or the
/// backlog), then its recorded exit.
async fn replay_finished(
    bs: &Babysit,
    id: &str,
    since: Option<u64>,
    protocol: u8,
    ready_payload: &[u8],
) -> Result<()> {
    let status = session::read_status(bs, id).await?;
    let mut stdout = tokio::io::stdout();
    let path = bs.output_log_path(id);
    if !replay_finished_log(&mut stdout, &path, since, protocol, ready_payload).await? {
        stdout.flush().await?;
        return Ok(());
    }
    let info = ExitInfo {
        code: status.exit_code,
        signaled: status.state == State::Killed,
    };
    attach::write_frame(&mut stdout, S_EXIT, &attach::exit_payload(Some(info))).await?;
    Ok(())
}

/// Output per frame when replaying a finished session's log.
const REPLAY_CHUNK: usize = 256 * 1024;

/// Replay a finished session's raw log for an attach: from `since`, or the
/// last MiB without it. Protocol 1 gets `S_READY` and offset frames, older
/// clients plain output frames. The log is streamed in bounded frames, so
/// neither memory nor the u32 frame length limits its size. A missing log
/// is empty. Returns whether the replay completed (the caller then sends the
/// exit); a bad offset or a read error has been reported instead (as
/// `S_ERROR`, or as the error for an old client).
async fn replay_finished_log<W>(
    out: &mut W,
    path: &std::path::Path,
    since: Option<u64>,
    protocol: u8,
    ready_payload: &[u8],
) -> Result<bool>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    // Report `message` the way this client understands; `Ok(false)` when it
    // was sent as a frame.
    async fn fail<W: tokio::io::AsyncWrite + Unpin>(
        out: &mut W,
        protocol: u8,
        ready: Option<&[u8]>,
        message: String,
    ) -> Result<bool> {
        if protocol == 0 {
            bail!(message);
        }
        if let Some(ready) = ready {
            attach::write_frame(out, S_READY, ready).await?;
        }
        attach::write_frame(out, S_ERROR, message.as_bytes()).await?;
        Ok(false)
    }
    let ready = Some(ready_payload);
    let opened = match tokio::fs::File::open(path).await {
        Ok(file) => match file.metadata().await {
            Ok(meta) => Some((file, meta.len())),
            Err(error) => {
                return fail(out, protocol, ready, format!("reading output log: {error}")).await;
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return fail(out, protocol, ready, format!("reading output log: {error}")).await;
        }
    };
    let len = opened.as_ref().map_or(0, |(_, len)| *len);
    let start = match since {
        Some(offset) if offset > len => {
            let message = format!("resume offset {offset} is beyond output end {len}");
            return fail(out, protocol, ready, message).await;
        }
        Some(offset) => offset,
        None => len.saturating_sub(1 << 20),
    };
    if protocol >= 1 {
        attach::write_frame(out, S_READY, ready_payload).await?;
    }
    let Some((mut file, _)) = opened else {
        return Ok(true);
    };
    if start >= len {
        return Ok(true);
    }
    if let Err(error) = file.seek(std::io::SeekFrom::Start(start)).await {
        return fail(out, protocol, None, format!("reading output log: {error}")).await;
    }
    let mut file = file.take(len - start);
    // Room for the offset prefix of protocol 1 frames.
    let mut buf = vec![0u8; 8 + REPLAY_CHUNK];
    let mut offset = start;
    loop {
        let n = match file.read(&mut buf[8..]).await {
            Ok(0) => return Ok(true),
            Ok(n) => n,
            Err(error) => {
                return fail(out, protocol, None, format!("reading output log: {error}")).await;
            }
        };
        if protocol >= 1 {
            buf[..8].copy_from_slice(&offset.to_be_bytes());
            attach::write_frame(out, S_OUTPUT_OFFSET, &buf[..8 + n]).await?;
        } else {
            attach::write_frame(out, S_OUTPUT, &buf[8..8 + n]).await?;
        }
        offset += n as u64;
    }
}

/// Bytes buffered in each direction between an attach client and its
/// bridge's exec client.
const BRIDGE_PIPE: usize = 64 * 1024;

/// How long an attach waits for a bridge's call to return once the bridge's
/// output has ended (the call closes the output as it returns).
const BRIDGE_EXIT_WAIT: Duration = Duration::from_secs(5);

/// A remote `__remote-bridge` running for an attach client: its stdin and
/// stdout, relayed by an exec client in a task of its own (its stderr is
/// this process's). Dropping it ends the connection, and the remote serve
/// hangs up the bridge. Once the connection has ended, `output` reads EOF
/// and writes to `input` fail.
struct Bridge {
    input: tokio::io::DuplexStream,
    output: tokio::io::DuplexStream,
    connection: BridgeConnection,
}

/// The task relaying a [`Bridge`], which returns the call's exit code (see
/// [`exec`]): ended when dropped or killed.
struct BridgeConnection(tokio::task::JoinHandle<Result<i32>>);

/// How a bridge's call ended.
enum BridgeOutcome {
    /// The transport failed ([`TRANSPORT_FAILURE`]), the remote bridge was
    /// killed by a signal (its serve restarting or shutting down), or the
    /// outcome is not known: a new connection may work.
    Transport,
    /// The remote bridge itself failed (the session is unknown there, its
    /// state unreadable), or the call could not be made at all: another
    /// connection fails the same way.
    Failed(anyhow::Error),
    /// The detach hotkey or an exit signal ended the wait for the outcome.
    Interrupted(Interrupt),
}

impl BridgeConnection {
    /// End the connection now.
    fn kill(&mut self) {
        self.0.abort();
    }

    /// How the call ended, once the bridge's output has ended. Call it once.
    /// The wait honors the detach hotkey and exit signals; a terminal's
    /// keystrokes are dropped meanwhile (no session is ready for them).
    async fn outcome(&mut self, terminal: &mut Terminal) -> BridgeOutcome {
        let wait = tokio::time::timeout(BRIDGE_EXIT_WAIT, &mut self.0);
        let exit = match attach::unless_interrupted(wait, terminal, &mut Vec::new()).await {
            Ok(exit) => exit,
            Err(interrupt) => return BridgeOutcome::Interrupted(interrupt),
        };
        match exit {
            // `exec` reports a remote command killed by signal n as 128 + n,
            // and a transport failure as 255.
            Ok(Ok(Ok(code))) if code >= attach::SIGNAL_EXIT_BASE => BridgeOutcome::Transport,
            Ok(Ok(Ok(code))) => BridgeOutcome::Failed(anyhow::anyhow!(
                "the remote attach bridge exited with code {code} before the session was ready"
            )),
            Ok(Ok(Err(error))) => BridgeOutcome::Failed(error),
            Ok(Err(_)) | Err(_) => BridgeOutcome::Transport,
        }
    }
}

impl Drop for BridgeConnection {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn spawn_bridge(bs: &Babysit, host: &str, id: &str) -> Result<Bridge> {
    // An invalid host fails here rather than as a lost connection.
    tailnet_name(host)?;
    let args = vec!["__remote-bridge".into(), "--session".into(), id.into()];
    let (input, remote_stdin) = tokio::io::duplex(BRIDGE_PIPE);
    let (remote_stdout, output) = tokio::io::duplex(BRIDGE_PIPE);
    let (bs, host) = (bs.clone(), host.to_owned());
    // The pipes close when the call ends, whichever way it ends.
    let task = tokio::spawn(async move {
        exec(
            &bs,
            &host,
            &args,
            false,
            Some(remote_stdin),
            remote_stdout,
            tokio::io::stderr(),
        )
        .await
    });
    Ok(Bridge {
        input,
        output,
        connection: BridgeConnection(task),
    })
}

#[derive(Clone, Copy)]
struct ReconnectTarget<'a> {
    host: &'a str,
    id: &'a str,
    visual: bool,
    /// Whether stdin is a terminal (see `attach_in`).
    interactive: bool,
}

struct ReconnectStatus {
    attempt: u32,
    disconnected_at: Instant,
    initial_reason: String,
    latest_reason: String,
    last_offset: Option<u64>,
}

impl ReconnectStatus {
    fn new(reason: String, last_offset: Option<u64>) -> Self {
        Self {
            attempt: 0,
            disconnected_at: Instant::now(),
            initial_reason: reason.clone(),
            latest_reason: reason,
            last_offset,
        }
    }

    fn update(&mut self, reason: String, last_offset: Option<u64>) {
        self.latest_reason = reason;
        if last_offset.is_some() {
            self.last_offset = last_offset;
        }
    }

    fn render(&self, host: &str, id: &str, phase: &str) -> String {
        let elapsed = self.disconnected_at.elapsed().as_secs_f32();
        let offset = self
            .last_offset
            .map_or_else(|| "unknown".into(), |value| value.to_string());
        let latest = if self.latest_reason == self.initial_reason {
            String::new()
        } else {
            format!("\r\nLatest failure: {}", self.latest_reason)
        };
        format!(
            "\x1b[2J\x1b[H\
             babysit: remote connection lost\r\n\r\n\
             Host:            {host}\r\n\
             Session:         {id}\r\n\
             Offline:         {elapsed:.1}s\r\n\
             Last raw offset: {offset}\r\n\
             Reason:          {}{latest}\r\n\r\n\
             {phase}\r\n\
             Input while offline is discarded. Detach: Ctrl-\\ Ctrl-\\\r\n",
            self.initial_reason
        )
    }

    fn show_waiting(&self, out: &mut OutputSink, target: ReconnectTarget<'_>, delay: Duration) {
        let (host, id) = (target.host, target.id);
        let phase = format!(
            "Reconnecting:    attempt {} in {:.2}s",
            self.attempt.saturating_add(1),
            delay.as_secs_f32()
        );
        if target.visual {
            out.display(self.render(host, id, &phase).as_bytes());
        } else {
            eprintln!(
                "babysit: connection to {host} lost ({}); reconnecting attempt {} in {:.2}s",
                self.latest_reason,
                self.attempt.saturating_add(1),
                delay.as_secs_f32()
            );
        }
    }

    fn show_connecting(&mut self, out: &mut OutputSink, target: ReconnectTarget<'_>) {
        self.attempt = self.attempt.saturating_add(1);
        if target.visual {
            let phase = format!("Reconnecting:    attempt {} in progress...", self.attempt);
            out.display(self.render(target.host, target.id, &phase).as_bytes());
        }
    }
}

/// Clear the reconnect display.
const CLEAR_SCREEN: &[u8] = b"\x1b[2J\x1b[H";

fn ready_uses_tty(payload: &[u8]) -> bool {
    payload.first().copied().unwrap_or(1) != 0
}

/// How a wait between connections ended.
#[derive(Debug, PartialEq, Eq)]
enum Wait {
    /// Connect again.
    Retry,
    /// The user pressed the detach hotkey.
    Detach,
    /// SIGTERM or SIGHUP: exit with this code.
    Signal(i32),
}

async fn reconnect_after_loss(
    status: &mut Option<ReconnectStatus>,
    target: ReconnectTarget<'_>,
    reason: String,
    last_offset: Option<u64>,
    delay: Duration,
    terminal: &mut Terminal,
) -> Wait {
    match status {
        Some(status) => status.update(reason, last_offset),
        None => *status = Some(ReconnectStatus::new(reason, last_offset)),
    }
    let status = status.as_mut().expect("reconnect status was initialized");
    status.show_waiting(&mut terminal.output, target, delay);
    // Piped input is not read while waiting: it stays queued for the next
    // connection.
    let wait = if target.interactive {
        wait_reconnect(delay, &mut terminal.input, &mut terminal.signals).await
    } else {
        tokio::select! {
            _ = tokio::time::sleep(delay) => Wait::Retry,
            signal = terminal.signals.next(false) => match signal {
                TerminalSignal::Exit(code) => Wait::Signal(code),
                TerminalSignal::Resize(..) => unreachable!("resizes were not asked for"),
            },
        }
    };
    match wait {
        Wait::Retry => status.show_connecting(&mut terminal.output, target),
        Wait::Detach if target.visual => terminal.output.display(CLEAR_SCREEN),
        _ => {}
    }
    wait
}

/// Why a remote attach connection ended, and the error to fail with when it
/// is not resumed.
struct Loss {
    /// Shown while reconnecting.
    reason: String,
    /// The error when reconnecting is off (`attach --no-reconnect`).
    fatal: anyhow::Error,
    /// The error when no connection was ready yet (default: `fatal`).
    initial: Option<anyhow::Error>,
    /// Whether a stream without stable offsets (`--view-cmd`) makes the loss
    /// fatal.
    needs_resumable: bool,
}

impl Loss {
    fn new(reason: impl Into<String>, fatal: impl Into<anyhow::Error>) -> Self {
        Self {
            reason: reason.into(),
            fatal: fatal.into(),
            initial: None,
            needs_resumable: true,
        }
    }

    /// A loss of the stream after the handshake: fatal without reconnects.
    fn disconnected(reason: impl Into<String>) -> Self {
        Self::new(
            reason,
            anyhow::anyhow!("remote attach transport disconnected"),
        )
    }

    /// A loss before the session acknowledged the attach: `error` when no
    /// connection was ready yet.
    fn in_handshake(mut self, error: impl Into<anyhow::Error>) -> Self {
        self.initial = Some(error.into());
        self.needs_resumable = false;
        self
    }
}

/// How the wait for a connection's readiness ended.
enum Handshake {
    /// `S_READY`; whether the session runs in a PTY.
    Ready(bool),
    /// The remote bridge answered with `S_ERROR`: the attach cannot work
    /// (the session's supervisor is gone, its state is unreadable, ...).
    Refused(String),
    /// The bridge's output ended without an answer.
    Closed,
    /// Reading the bridge's output failed (transport).
    Lost(std::io::Error),
    /// The detach hotkey or an exit signal.
    Interrupted(Interrupt),
}

/// End a remote attach on the detach hotkey or an exit signal, cleaning up
/// the terminal: the exit code. `reconnecting`: the reconnect display is
/// shown, and a detach clears it.
fn leave(
    child: &mut BridgeConnection,
    terminal: &mut Terminal,
    interrupt: Interrupt,
    reconnecting: bool,
) -> i32 {
    child.kill();
    if reconnecting && interrupt == Interrupt::Detach {
        terminal.output.display(CLEAR_SCREEN);
    }
    terminal.finish(true);
    interrupt.exit_code()
}

/// Attach to a remote session. `since`: start at this raw-log offset instead
/// of replaying the backlog (later reconnects resume from the last offset
/// either way). `end_input`: this is the client of a foreground `run`, so
/// piped stdin reaching EOF ends the command's input (see
/// [`attach::attach_run`]).
///
/// The terminal side ([`Terminal`]) is the local attach's: status queries
/// are stripped and `--no-tty` line ends translated for a terminal, the
/// detach hotkey is read only from a terminal, SIGTERM and SIGHUP clean up.
pub async fn attach_in(
    bs: &Babysit,
    host: &str,
    id: String,
    reconnect: bool,
    since: Option<u64>,
    end_input: bool,
) -> Result<i32> {
    crate::run::catch_sigpipe();
    let mut terminal = Terminal::enter()?;
    let target = AttachTarget {
        host,
        id: &id,
        reconnect,
        since,
        end_input,
    };
    attach_with(&mut terminal, target, || spawn_bridge(bs, host, &id)).await
}

/// What [`attach_with`] attaches to (see [`attach_in`]).
#[derive(Clone, Copy)]
struct AttachTarget<'a> {
    host: &'a str,
    id: &'a str,
    reconnect: bool,
    since: Option<u64>,
    end_input: bool,
}

/// The remote attach loop, connecting through `open` (a new bridge per
/// connection).
async fn attach_with(
    terminal: &mut Terminal,
    target: AttachTarget<'_>,
    mut open: impl FnMut() -> Result<Bridge>,
) -> Result<i32> {
    let AttachTarget {
        host,
        id,
        reconnect,
        since,
        end_input,
    } = target;
    // A human at a terminal must not have keystrokes typed while offline
    // replayed into the program, so those are dropped. Piped input (a line
    // protocol driven through attach) is data instead: keep it queued and
    // deliver it once connected.
    let interactive = terminal.stdin_is_terminal();
    let end_input = end_input && !interactive;
    let mut cursor: Option<u64> = since;
    let mut resumable = true;
    let mut established_once = false;
    let mut delay = Duration::from_millis(250);
    let mut visual_reconnect = false;
    let mut reconnect_status = None;
    // Piped input whose write to a bridge failed: sent first once the next
    // connection is ready. Only input that no connection took is kept (a
    // loss after a successful write fails the attach, see `handed_input`).
    // A write fails only once the bridge's call has ended, so a frame whose
    // write failed is queued whole; the exec client may in theory already
    // have relayed a part of it, which the next connection then repeats.
    let mut unsent: VecDeque<Vec<u8>> = VecDeque::new();
    // stdin reached EOF and END_INPUT is still to be sent, after `unsent`.
    let mut end_unsent = false;

    loop {
        let Bridge {
            input: mut child_in,
            output: child_out,
            connection: mut child,
        } = open()?;
        // Piped input was handed to this connection. Nothing acknowledges
        // it, so after a loss nobody knows how much of it arrived.
        let mut handed_input = false;
        // This connection took END_INPUT. Without input data before it, a
        // loss sends it again on the next connection: a lost end of input
        // would leave the command waiting for input forever. A pipe session
        // ignores a second end; a PTY session gets a second end-of-file if
        // the first one did arrive.
        let mut handed_end = false;
        // Shown on detach while the reconnect display is up.
        let reconnecting = reconnect_status.is_some() && visual_reconnect;
        let loss = 'connection: {
            let (cols, rows) = terminal.size();
            let hello = serde_json::to_vec(&Request::Attach {
                cols,
                rows,
                since: cursor,
                protocol: REMOTE_PROTOCOL as u8,
            })?;
            let mut request = hello;
            request.push(b'\n');
            // A terminal's keystrokes are dropped until the session is ready.
            let write = child_in.write_all(&request);
            match attach::unless_interrupted(write, terminal, &mut Vec::new()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    // The bridge's call has already ended (a duplex write
                    // fails only then).
                    let reason = format!("failed to send the attach request: {error}");
                    break 'connection Loss::disconnected(reason.clone())
                        .in_handshake(anyhow::anyhow!(reason));
                }
                Err(interrupt) => return Ok(leave(&mut child, terminal, interrupt, reconnecting)),
            }
            // Cancel-safe: stdin and timers win the selects below mid-frame.
            let mut reader = attach::FrameReader::new(BufReader::new(child_out));

            // Longer than a dial through the local serve (28 seconds, see
            // `tailnet::serve`), so a slow first dial to a restarted peer is
            // not cut off and retried.
            let handshake = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    tokio::select! {
                        frame = reader.next() => match frame {
                            Ok(Some((S_READY, payload))) => return Handshake::Ready(ready_uses_tty(&payload)),
                            Ok(Some((S_ERROR, payload))) => {
                                return Handshake::Refused(String::from_utf8_lossy(&payload).into_owned());
                            }
                            Ok(Some(_)) => {}
                            Ok(None) => return Handshake::Closed,
                            Err(error) => return Handshake::Lost(error),
                        },
                        // A terminal's keystrokes are dropped until the
                        // session is ready, but detach works.
                        event = terminal.input.next(), if interactive => {
                            if let InputEvent::Detach(_) = event {
                                return Handshake::Interrupted(Interrupt::Detach);
                            }
                        }
                        signal = terminal.signals.next(false) => {
                            if let TerminalSignal::Exit(code) = signal {
                                return Handshake::Interrupted(Interrupt::Exit(code));
                            }
                        }
                    }
                }
            })
            .await;

            match handshake {
                Ok(Handshake::Ready(remote_tty)) => {
                    established_once = true;
                    delay = Duration::from_millis(250);
                    visual_reconnect = terminal.stdout_is_terminal() && remote_tty;
                    if reconnect_status.take().is_some() && visual_reconnect {
                        terminal.output.display(CLEAR_SCREEN);
                    }
                    terminal.output.set_session_tty(remote_tty);
                    // The ready frame can win select while stdin chunks are already
                    // queued. Drain them too: nothing typed before readiness may
                    // leak into the resumed program, but detach must still work.
                    if terminal.input.discard_queued() {
                        child.kill();
                        terminal.finish(true);
                        return Ok(0);
                    }
                    terminal.input.discard_pending();
                }
                Ok(Handshake::Interrupted(interrupt)) => {
                    return Ok(leave(&mut child, terminal, interrupt, reconnecting));
                }
                // An answer of the remote bridge, not a transport failure:
                // another connection gets the same answer.
                Ok(Handshake::Refused(message)) => {
                    child.kill();
                    bail!("remote attach failed: {message}");
                }
                Ok(Handshake::Closed) => match child.outcome(terminal).await {
                    BridgeOutcome::Transport => {
                        break 'connection Loss::disconnected(
                            "remote attach bridge closed before the attach handshake completed",
                        )
                        .in_handshake(anyhow::anyhow!(
                            "remote attach bridge closed before the remote session was ready"
                        ));
                    }
                    BridgeOutcome::Failed(error) => {
                        return Err(error.context(format!("remote attach to session {id} failed")));
                    }
                    BridgeOutcome::Interrupted(interrupt) => {
                        return Ok(leave(&mut child, terminal, interrupt, reconnecting));
                    }
                },
                Ok(Handshake::Lost(error)) => {
                    let reason = format!("attach handshake failed: {error}");
                    break 'connection Loss::new(reason.clone(), anyhow::anyhow!(reason.clone()))
                        .in_handshake(anyhow::anyhow!(reason));
                }
                Err(_) => {
                    break 'connection Loss::new(
                        "timed out waiting for the attach handshake",
                        anyhow::anyhow!("remote attach transport timed out"),
                    )
                    .in_handshake(anyhow::anyhow!(
                        "timed out waiting for remote attach handshake"
                    ));
                }
            }

            // Input the previous connection could not take goes first
            // (piped input: no keystrokes are read meanwhile).
            while let Some(bytes) = unsent.front() {
                match attach::send_frame(&mut child_in, C_INPUT, bytes, terminal).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        break 'connection Loss::disconnected(format!(
                            "failed to send remote input: {error}"
                        ));
                    }
                    Err(interrupt) => return Ok(leave(&mut child, terminal, interrupt, false)),
                }
                unsent.pop_front();
                handed_input = true;
            }
            if end_unsent {
                match attach::send_frame(&mut child_in, C_END_INPUT, &[], terminal).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        break 'connection Loss::disconnected(format!(
                            "failed to send the end of remote input: {error}"
                        ));
                    }
                    Err(interrupt) => return Ok(leave(&mut child, terminal, interrupt, false)),
                }
                end_unsent = false;
                handed_end = true;
            }

            loop {
                tokio::select! {
                    frame = reader.next() => match frame {
                        Ok(Some((S_OUTPUT_OFFSET, payload))) if payload.len() >= 8 => {
                            let start = u64::from_be_bytes(payload[..8].try_into().unwrap());
                            let bytes = &payload[8..];
                            let (skip, next) = match offset_frame_progress(cursor, start, bytes.len()) {
                                Ok(progress) => progress,
                                Err((expected, received)) => {
                                    let gap = format!(
                                        "remote output gap: expected offset {expected}, received {received}"
                                    );
                                    let mut loss = Loss::new(gap.clone(), anyhow::anyhow!(gap));
                                    loss.needs_resumable = false;
                                    break 'connection loss;
                                }
                            };
                            if show(terminal, &bytes[skip..])? {
                                child.kill();
                                terminal.finish(false);
                                return Ok(attach::STDOUT_CLOSED_EXIT);
                            }
                            cursor = Some(next);
                        }
                        Ok(Some((S_OUTPUT, payload))) => {
                            if show(terminal, &payload)? {
                                child.kill();
                                terminal.finish(false);
                                return Ok(attach::STDOUT_CLOSED_EXIT);
                            }
                            cursor = None;
                            resumable = false;
                        }
                        Ok(Some((S_ERROR, payload))) => {
                            // Once output was shown, the caller's `Terminal`
                            // cleans up as it is dropped.
                            child.kill();
                            bail!("remote attach failed: {}", String::from_utf8_lossy(&payload));
                        }
                        Ok(Some((S_EXIT, payload))) => {
                            child.kill();
                            let (signaled, code) = attach::parse_exit_status(&payload);
                            terminal.finish(signaled);
                            return Ok(code);
                        }
                        Ok(Some((S_DETACHED, _))) => {
                            child.kill();
                            terminal.finish(true);
                            return Ok(0);
                        }
                        Ok(Some((S_READY, _))) | Ok(Some(_)) => {}
                        Ok(None) => break 'connection Loss::disconnected("remote attach stream closed"),
                        Err(error) => {
                            break 'connection Loss::disconnected(format!(
                                "remote attach stream failed: {error}"
                            ));
                        }
                    },
                    event = terminal.input.next() => {
                        let (bytes, end) = match event {
                            InputEvent::Data(bytes) => (bytes, false),
                            InputEvent::Detach(bytes) => {
                                // Best effort: the user leaves either way.
                                if !bytes.is_empty() {
                                    attach::write_frame_now(&mut child_in, C_INPUT, &bytes).await;
                                }
                                return Ok(leave(&mut child, terminal, Interrupt::Detach, false));
                            }
                            InputEvent::End(bytes) => (bytes, true),
                        };
                        if !bytes.is_empty() {
                            match attach::send_frame(&mut child_in, C_INPUT, &bytes, terminal).await {
                                Ok(Ok(())) => handed_input |= !interactive,
                                Ok(Err(error)) => {
                                    // Keystrokes typed during the write
                                    // are lost with the connection, as
                                    // all offline keystrokes are.
                                    if !interactive {
                                        unsent.push_back(bytes);
                                    }
                                    end_unsent = end && end_input;
                                    break 'connection Loss::disconnected(format!(
                                        "failed to send remote input: {error}"
                                    ));
                                }
                                Err(interrupt) => {
                                    return Ok(leave(&mut child, terminal, interrupt, false));
                                }
                            }
                        }
                        if end && end_input {
                            match attach::send_frame(&mut child_in, C_END_INPUT, &[], terminal).await {
                                Ok(Ok(())) => handed_end = true,
                                Ok(Err(error)) => {
                                    end_unsent = true;
                                    break 'connection Loss::disconnected(format!(
                                        "failed to send the end of remote input: {error}"
                                    ));
                                }
                                Err(interrupt) => {
                                    return Ok(leave(&mut child, terminal, interrupt, false));
                                }
                            }
                        }
                    },
                    signal = terminal.signals.next(true) => match signal {
                        TerminalSignal::Resize(cols, rows) => {
                            let payload = attach::resize_payload(cols, rows);
                            match attach::send_frame(&mut child_in, C_RESIZE, &payload, terminal).await {
                                Ok(Ok(())) => {}
                                Ok(Err(error)) => {
                                    break 'connection Loss::disconnected(format!(
                                        "failed to resize the remote terminal: {error}"
                                    ));
                                }
                                Err(interrupt) => {
                                    return Ok(leave(&mut child, terminal, interrupt, false));
                                }
                            }
                        }
                        TerminalSignal::Exit(code) => {
                            return Ok(leave(&mut child, terminal, Interrupt::Exit(code), false));
                        }
                    },
                }
            }
        };

        // The connection is lost: resume it, or fail.
        child.kill();
        if !established_once {
            return Err(loss.initial.unwrap_or(loss.fatal));
        }
        if !reconnect {
            return Err(loss.fatal);
        }
        if loss.needs_resumable && !resumable {
            bail!("remote reconnect is unavailable for --view-cmd streams");
        }
        if handed_input {
            bail!(
                "connection to {host} lost after piped input was sent to session {id} ({}): \
                 how much of it arrived is unknown, so the attach does not reconnect; \
                 the session keeps running (check it with `babysit --host {host} status -s {id}`)",
                loss.reason
            );
        }
        end_unsent |= handed_end;
        let wait = reconnect_after_loss(
            &mut reconnect_status,
            ReconnectTarget {
                host,
                id,
                visual: visual_reconnect,
                interactive,
            },
            loss.reason,
            cursor,
            delay,
            terminal,
        )
        .await;
        match wait {
            Wait::Retry => {}
            Wait::Detach => {
                terminal.finish(true);
                return Ok(0);
            }
            Wait::Signal(code) => {
                terminal.finish(true);
                return Ok(code);
            }
        }
        if visual_reconnect {
            // The next connection replays the backlog onto a cleared screen.
            cursor = None;
            terminal.output.restart();
        }
        delay = (delay * 2).min(Duration::from_secs(5));
    }
}

/// Show session output: `Ok(true)` when stdout's reader is gone (the attach
/// ends with [`attach::STDOUT_CLOSED_EXIT`], leaving the session running).
fn show(terminal: &mut Terminal, bytes: &[u8]) -> Result<bool> {
    match terminal.output.show(bytes) {
        Ok(()) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(true),
        Err(error) => Err(anyhow::Error::new(error).context("writing remote output")),
    }
}

fn offset_frame_progress(
    cursor: Option<u64>,
    start: u64,
    len: usize,
) -> std::result::Result<(usize, u64), (u64, u64)> {
    let expected = cursor.unwrap_or(start);
    if start > expected {
        return Err((expected, start));
    }
    let skip = usize::try_from(expected.saturating_sub(start))
        .unwrap_or(usize::MAX)
        .min(len);
    let end = start.saturating_add(len as u64);
    Ok((skip, expected.max(end)))
}

/// Wait `delay` before reconnecting a terminal: keystrokes are dropped, but
/// detach and SIGTERM/SIGHUP work.
async fn wait_reconnect(
    delay: Duration,
    input: &mut TerminalInput,
    signals: &mut TerminalSignals,
) -> Wait {
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = &mut sleep => {
                input.discard_pending();
                return Wait::Retry;
            }
            // After stdin's end this is never ready: the delay runs out.
            event = input.next() => if let InputEvent::Detach(_) = event {
                return Wait::Detach;
            },
            signal = signals.next(false) => if let TerminalSignal::Exit(code) = signal {
                return Wait::Signal(code);
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    /// A remote call that outlives the capture timeout is a transport
    /// failure (an unknown outcome), not a plain error.
    #[tokio::test(start_paused = true)]
    async fn a_capture_timeout_is_a_transport_failure() {
        let never = std::future::pending::<Result<RemoteOutput>>();
        let output = within_capture_timeout(CAPTURE_TIMEOUT, never)
            .await
            .unwrap();
        assert_eq!(output.code, TRANSPORT_FAILURE);
        assert!(String::from_utf8_lossy(&output.stderr).contains("timed out"));
        let quick = async {
            Ok(RemoteOutput {
                code: 3,
                stdout: b"out".to_vec(),
                stderr: Vec::new(),
            })
        };
        let output = within_capture_timeout(CAPTURE_TIMEOUT, quick)
            .await
            .unwrap();
        assert_eq!((output.code, output.stdout), (3, b"out".to_vec()));
    }

    async fn frames(bytes: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut reader = bytes;
        let mut frames = Vec::new();
        while let Some(frame) = attach::read_frame(&mut reader).await.unwrap() {
            frames.push(frame);
        }
        frames
    }

    fn replay_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "babysit-replay-test-{}-{}",
            std::process::id(),
            crate::session::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A finished log is replayed in bounded offset frames that join up to
    /// exactly the requested range.
    #[tokio::test]
    async fn finished_log_replay_streams_bounded_frames() {
        let dir = replay_dir();
        let path = dir.join("output.log");
        let data: Vec<u8> = (0..(3 << 20) + 17).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        for (since, start) in [(Some(5), 5usize), (None, data.len() - (1 << 20))] {
            let mut out = Vec::new();
            assert!(
                replay_finished_log(&mut out, &path, since, 1, &[0])
                    .await
                    .unwrap()
            );
            let frames = frames(&out).await;
            assert_eq!(frames[0], (S_READY, vec![0]));
            let mut next = start as u64;
            let mut replayed = Vec::new();
            for (tag, payload) in &frames[1..] {
                assert_eq!(*tag, S_OUTPUT_OFFSET);
                assert!(payload.len() <= 8 + REPLAY_CHUNK);
                let offset = u64::from_be_bytes(payload[..8].try_into().unwrap());
                assert_eq!(offset, next);
                next += (payload.len() - 8) as u64;
                replayed.extend_from_slice(&payload[8..]);
            }
            assert!(replayed == data[start..], "replay differs from {since:?}");
        }
        // Old clients get the same bytes as plain output frames.
        let mut out = Vec::new();
        assert!(
            replay_finished_log(&mut out, &path, Some(0), 0, &[1])
                .await
                .unwrap()
        );
        let replayed: Vec<u8> = frames(&out)
            .await
            .into_iter()
            .flat_map(|(tag, payload)| {
                assert_eq!(tag, S_OUTPUT);
                payload
            })
            .collect();
        assert!(replayed == data);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A missing log is empty; an unreadable one is an error, not an empty
    /// replay; an offset past the end is an error.
    #[tokio::test]
    async fn finished_log_replay_reports_read_errors() {
        let dir = replay_dir();
        let mut out = Vec::new();
        let missing = dir.join("missing.log");
        assert!(
            replay_finished_log(&mut out, &missing, None, 1, &[1])
                .await
                .unwrap()
        );
        assert_eq!(frames(&out).await, [(S_READY, vec![1])]);

        // A directory opens but cannot be read.
        let mut out = Vec::new();
        let unreadable = dir.clone();
        assert!(
            !replay_finished_log(&mut out, &unreadable, Some(0), 1, &[1])
                .await
                .unwrap()
        );
        let frames_read = frames(&out).await;
        let (tag, message) = frames_read.last().unwrap();
        assert_eq!(*tag, S_ERROR);
        assert!(String::from_utf8_lossy(message).contains("reading output log"));
        assert!(
            replay_finished_log(&mut Vec::new(), &unreadable, Some(0), 0, &[1])
                .await
                .is_err()
        );

        let path = dir.join("output.log");
        std::fs::write(&path, b"abc").unwrap();
        let mut out = Vec::new();
        assert!(
            !replay_finished_log(&mut out, &path, Some(4), 1, &[1])
                .await
                .unwrap()
        );
        let frames_read = frames(&out).await;
        assert_eq!(frames_read[0], (S_READY, vec![1]));
        assert_eq!(frames_read[1].0, S_ERROR);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_hosts_are_tailnet_hosts_only() {
        assert_eq!(tailnet_name("ts://box").unwrap(), "box");
        assert_eq!(tailnet_name("ts://yusuke-t4-3").unwrap(), "yusuke-t4-3");
        for host in ["user@host", "ssh-alias", "", "-oProxyCommand=bad"] {
            let error = tailnet_name(host).unwrap_err().to_string();
            assert!(error.contains("ts://<name>"), "{host}: {error}");
        }
        for host in ["ts://", "ts://a/b", "ts://-x"] {
            assert!(tailnet_name(host).is_err(), "{host}");
        }
    }

    /// Once a bridge's connection has ended (here: no local serve to dial),
    /// its output ends and input is refused rather than silently taken, so
    /// an attach keeps piped input it could not send for the next connection.
    #[tokio::test]
    async fn a_bridge_whose_connection_ended_refuses_input() {
        use tokio::io::AsyncReadExt;
        let dir = replay_dir();
        let bs = Babysit::new(&dir).with_sockets_dir(dir.join("sockets"));
        let Bridge {
            mut input,
            mut output,
            mut connection,
        } = spawn_bridge(&bs, "ts://box", "s1").unwrap();
        let mut read = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), output.read_to_end(&mut read))
            .await
            .expect("the bridge output did not end")
            .unwrap();
        assert!(read.is_empty());
        let (_tx, mut terminal, _) = piped_terminal();
        let outcome = connection.outcome(&mut terminal).await;
        // Without the tailnet feature the call cannot be made at all.
        assert_eq!(
            matches!(outcome, BridgeOutcome::Transport),
            cfg!(feature = "tailnet")
        );
        assert!(input.write_all(b"input\n").await.is_err());
        assert!(spawn_bridge(&bs, "user@host", "s1").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn only_commands_that_read_stdin_forward_it() {
        use RemoteStdin::{Closed, Forward};
        let cases: &[(&[&str], RemoteStdin)] = &[
            (&["events"], Forward),
            (
                &["events", "--namespace", "ns", "--interval", "1s"],
                Forward,
            ),
            (&["__remote-bridge", "--session", "s1"], Forward),
            (&["attach", "-s", "s1"], Forward),
            (&["a", "-s", "s1", "--from-now"], Forward),
            (&["run", "--", "sh"], Forward),
            (
                &["run", "--id", "x", "--detach", "--json", "--", "sh"],
                Closed,
            ),
            (&["run", "-d", "--", "cat"], Closed),
            (&["__remote-info"], Closed),
            (&["__host-info"], Closed),
            (&["host-label", "Work Mac"], Closed),
            (&["host-description", "GPU box"], Closed),
            (&["list", "--json"], Closed),
            (&["ls"], Closed),
            (&["list", "--watch"], Closed),
            (&["status", "-s", "s1", "--json"], Closed),
            (&["log", "-s", "s1", "-f"], Closed),
            (&["screenshot", "-s", "s1"], Closed),
            (&["cat", "-s", "s1", "a.txt"], Closed),
            (&["put", "-s", "s1", "--", "a.txt"], Forward),
            (&["wait", "-s", "s1"], Closed),
            (&["send", "-s", "s1", "text"], Closed),
            (&["key", "-s", "s1", "Enter"], Closed),
            (&["expect", "-s", "s1", "re"], Closed),
            (&["wait-idle", "-s", "s1"], Closed),
            (&["kill", "-s", "s1"], Closed),
            (&["title", "-s", "s1", "--", "-t"], Closed),
            // Unknown to this version (or not parseable): relay stdin.
            (&["future-command"], Forward),
            (&[], Forward),
        ];
        for (args, expected) in cases {
            assert_eq!(remote_stdin(&argv(args)), *expected, "{args:?}");
        }
    }

    #[test]
    fn strips_only_global_host_before_separator() {
        let raw = vec![
            "--host".into(),
            "dev".into(),
            "run".into(),
            "--".into(),
            "cmd".into(),
            "--host".into(),
            "inner".into(),
        ];
        assert_eq!(
            strip_host_args(&raw).unwrap(),
            vec!["run", "--", "cmd", "--host", "inner"]
        );
        let raw = vec![
            "status".into(),
            "--host=dev".into(),
            "-s".into(),
            "x".into(),
        ];
        assert_eq!(strip_host_args(&raw).unwrap(), vec!["status", "-s", "x"]);
    }

    #[tokio::test]
    async fn handshake_drain_discards_queued_input_and_honors_detach() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut input = TerminalInput::new(rx, true);
        tx.send(b"offline input\x1c".to_vec()).unwrap();
        assert!(!input.discard_queued());
        input.discard_pending();
        tx.send(b"x".to_vec()).unwrap();
        assert_eq!(input.next().await, InputEvent::Data(b"x".to_vec()));

        tx.send(vec![0x1c, 0x1c]).unwrap();
        assert!(input.discard_queued());

        // Piped input is data: it stays queued for the next connection.
        let (tx, rx) = mpsc::unbounded_channel();
        let mut input = TerminalInput::new(rx, false);
        tx.send(vec![0x1c, 0x1c]).unwrap();
        assert!(!input.discard_queued());
        assert_eq!(input.next().await, InputEvent::Data(vec![0x1c, 0x1c]));
    }

    #[test]
    fn overlapping_offset_frames_never_move_the_cursor_backward() {
        assert_eq!(offset_frame_progress(Some(100), 80, 10), Ok((10, 100)));
        assert_eq!(offset_frame_progress(Some(100), 90, 20), Ok((10, 110)));
        assert_eq!(offset_frame_progress(Some(100), 101, 5), Err((100, 101)));
        assert_eq!(offset_frame_progress(None, 42, 5), Ok((0, 47)));
    }

    #[test]
    fn ready_payload_reports_worker_tty_mode_and_defaults_old_bridges_to_tty() {
        assert!(ready_uses_tty(&[]));
        assert!(ready_uses_tty(&[1]));
        assert!(!ready_uses_tty(&[0]));
    }

    #[test]
    fn reconnect_status_clears_stale_display_and_shows_details() {
        let status = ReconnectStatus::new("remote attach stream closed".into(), Some(42));
        let screen = status.render("devbox", "ab12", "Reconnecting:    attempt 1 in 0.25s");

        assert!(screen.starts_with("\x1b[2J\x1b[H"));
        assert!(screen.contains("Host:            devbox"));
        assert!(screen.contains("Session:         ab12"));
        assert!(screen.contains("Last raw offset: 42"));
        assert!(screen.contains("Reason:          remote attach stream closed"));
        assert!(screen.contains("Reconnecting:    attempt 1 in 0.25s"));
        assert!(screen.contains("Input while offline is discarded"));
        assert!(screen.contains("Detach: Ctrl-\\ Ctrl-\\"));
    }

    #[test]
    fn reconnect_status_tracks_repeated_attempts_and_latest_failure() {
        let mut status = ReconnectStatus::new("connection reset".into(), Some(99));
        status.attempt = 2;
        status.update("attach handshake failed: timeout".into(), Some(123));
        status.update("attach handshake failed again".into(), None);
        let screen = status.render("devbox", "ab12", "Reconnecting:    attempt 3 in 1.00s");

        assert!(screen.contains("Reason:          connection reset"));
        assert!(screen.contains("Latest failure: attach handshake failed again"));
        assert!(screen.contains("Last raw offset: 123"));
        assert!(screen.contains("Reconnecting:    attempt 3 in 1.00s"));
    }

    type ServerIn = BufReader<tokio::io::DuplexStream>;
    type ServerOut = tokio::io::DuplexStream;

    /// A bridge served by `server` in place of a remote `__remote-bridge`:
    /// it gets the attach request, then reads the client's frames and writes
    /// its own. What it returns is the call's exit code.
    fn fake_bridge<F, Fut>(server: F) -> Bridge
    where
        F: FnOnce(serde_json::Value, ServerIn, ServerOut) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = i32> + Send + 'static,
    {
        let (input, server_in) = tokio::io::duplex(BRIDGE_PIPE);
        let (server_out, output) = tokio::io::duplex(BRIDGE_PIPE);
        let task = tokio::spawn(async move {
            let mut reader = BufReader::new(server_in);
            let mut line = String::new();
            reader.read_line(&mut line).await?;
            let hello: serde_json::Value = serde_json::from_str(&line)?;
            Ok::<i32, anyhow::Error>(server(hello, reader, server_out).await)
        });
        Bridge {
            input,
            output,
            connection: BridgeConnection(task),
        }
    }

    async fn send(out: &mut ServerOut, tag: u8, payload: &[u8]) {
        attach::write_frame(out, tag, payload).await.unwrap();
    }

    fn exit_payload(signaled: bool, code: i32) -> Vec<u8> {
        let mut payload = vec![u8::from(signaled)];
        payload.extend_from_slice(&code.to_be_bytes());
        payload
    }

    /// A bridge that becomes ready, then loses its connection.
    fn lost_after_ready() -> Bridge {
        fake_bridge(|_, _, mut out| async move {
            send(&mut out, S_READY, &[1]).await;
            TRANSPORT_FAILURE
        })
    }

    /// Attach through `bridges`, one per connection: the result and the
    /// number of connections opened.
    async fn attach_through(
        terminal: &mut Terminal,
        bridges: Vec<Bridge>,
        end_input: bool,
    ) -> (Result<i32>, usize) {
        let mut bridges = VecDeque::from(bridges);
        let mut opened = 0;
        let target = AttachTarget {
            host: "ts://box",
            id: "s1",
            reconnect: true,
            since: None,
            end_input,
        };
        let result = attach_with(terminal, target, || {
            opened += 1;
            bridges
                .pop_front()
                .ok_or_else(|| anyhow::anyhow!("no more connections"))
        })
        .await;
        (result, opened)
    }

    fn piped_terminal() -> (
        mpsc::UnboundedSender<Vec<u8>>,
        Terminal,
        attach::SharedOutput,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let out = attach::SharedOutput::default();
        let terminal = Terminal::for_test(rx, false, false, Box::new(out.clone()));
        (tx, terminal, out)
    }

    /// After a first connection, an `S_ERROR` answer to the handshake (the
    /// supervisor is gone) or a remote bridge that failed ends the attach;
    /// only a transport failure or a bridge killed by a signal (its serve
    /// restarting) is retried.
    #[tokio::test(start_paused = true)]
    async fn only_transport_failures_before_the_handshake_are_retried() {
        let (_tx, mut terminal, _) = piped_terminal();
        let refused = fake_bridge(|_, _, mut out| async move {
            send(&mut out, S_ERROR, b"session s1 supervisor is not running").await;
            0
        });
        let (result, opened) =
            attach_through(&mut terminal, vec![lost_after_ready(), refused], false).await;
        let error = result.unwrap_err().to_string();
        assert!(error.contains("supervisor is not running"), "{error}");
        assert_eq!(opened, 2);

        let (_tx, mut terminal, _) = piped_terminal();
        let failed = fake_bridge(|_, _, _| async { 1 });
        let (result, opened) =
            attach_through(&mut terminal, vec![lost_after_ready(), failed], false).await;
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("exited with code 1"), "{error}");
        assert_eq!(opened, 2);

        let (_tx, mut terminal, _) = piped_terminal();
        let transport = fake_bridge(|_, _, _| async { TRANSPORT_FAILURE });
        let hung_up = fake_bridge(|_, _, _| async { 129 });
        let terminated = fake_bridge(|_, _, _| async { 143 });
        let works = fake_bridge(|_, _, mut out| async move {
            send(&mut out, S_READY, &[1]).await;
            send(&mut out, S_EXIT, &exit_payload(false, 7)).await;
            0
        });
        let (result, opened) = attach_through(
            &mut terminal,
            vec![lost_after_ready(), transport, hung_up, terminated, works],
            false,
        )
        .await;
        assert_eq!(result.unwrap(), 7);
        assert_eq!(opened, 5);
    }

    /// More piped input than the pipes to the bridge hold.
    const OVERFLOW: usize = 4 * BRIDGE_PIPE;

    /// A bridge that becomes ready, then types `typed` on the client's
    /// stdin a second apart, and never reads its input.
    fn never_reads(stdin: mpsc::UnboundedSender<Vec<u8>>, typed: Vec<Vec<u8>>) -> Bridge {
        fake_bridge(move |_, input, mut out| async move {
            send(&mut out, S_READY, &[1]).await;
            for bytes in typed {
                tokio::time::sleep(Duration::from_secs(1)).await;
                stdin.send(bytes).unwrap();
            }
            std::future::pending::<()>().await;
            drop((input, out, stdin));
            0
        })
    }

    /// Attach through one bridge; a hang fails the test.
    async fn attach_once(terminal: &mut Terminal, bridge: Bridge, end_input: bool) -> Result<i32> {
        let attach = attach_through(terminal, vec![bridge], end_input);
        let (result, opened) = tokio::time::timeout(Duration::from_secs(60), attach)
            .await
            .expect("the attach hung");
        assert_eq!(opened, 1);
        result
    }

    /// SIGTERM ends an attach whose input write is blocked (the remote
    /// command does not read its input), with the terminal cleanup.
    #[tokio::test(start_paused = true)]
    async fn a_signal_ends_an_attach_blocked_on_input() {
        let (tx, rx) = mpsc::unbounded_channel();
        let out = attach::SharedOutput::default();
        let mut terminal = Terminal::for_test(rx, false, true, Box::new(out.clone()));
        let (signal, signals) = TerminalSignals::injected();
        terminal.signals = signals;
        tx.send(vec![b'x'; OVERFLOW]).unwrap();
        let signaller = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            signal.send(143).unwrap();
            signal
        });
        let result = attach_once(&mut terminal, never_reads(tx, vec![]), true).await;
        assert_eq!(result.unwrap(), 143);
        drop(signaller);
        drop(terminal);
        assert_eq!(out.bytes(), attach::TERMINAL_CLEANUP);
    }

    /// The detach hotkey ends an attach whose keystrokes cannot be written
    /// (the remote program does not read its input).
    #[tokio::test(start_paused = true)]
    async fn detach_works_while_input_is_blocked() {
        let (tx, rx) = mpsc::unbounded_channel();
        let out = attach::SharedOutput::default();
        let mut terminal = Terminal::for_test(rx, true, true, Box::new(out.clone()));
        // Typed after the session is ready: input queued before is dropped.
        let typed = vec![vec![b'x'; OVERFLOW], vec![0x1c, 0x1c]];
        let result = attach_once(&mut terminal, never_reads(tx, typed), false).await;
        assert_eq!(result.unwrap(), 0);
        drop(terminal);
        assert_eq!(out.bytes(), attach::TERMINAL_CLEANUP);
    }

    /// Keystrokes typed while a write is blocked follow it, in order.
    #[tokio::test(start_paused = true)]
    async fn keystrokes_typed_during_a_blocked_write_follow_it() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut terminal = Terminal::for_test(rx, true, false, Box::new(std::io::sink()));
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let bridge = {
            let seen = seen.clone();
            fake_bridge(move |_, mut input, mut out| async move {
                send(&mut out, S_READY, &[1]).await;
                tokio::time::sleep(Duration::from_secs(1)).await;
                tx.send(vec![b'x'; OVERFLOW]).unwrap();
                // The client is blocked on that write: type more.
                tokio::time::sleep(Duration::from_secs(1)).await;
                tx.send(b"ab".to_vec()).unwrap();
                tokio::time::sleep(Duration::from_secs(1)).await;
                tx.send(b"c".to_vec()).unwrap();
                while seen.lock().unwrap().len() < OVERFLOW + 3 {
                    match attach::read_frame(&mut input).await.unwrap() {
                        Some((C_INPUT, payload)) => seen.lock().unwrap().extend(payload),
                        other => panic!("unexpected frame {other:?}"),
                    }
                }
                send(&mut out, S_EXIT, &exit_payload(false, 0)).await;
                0
            })
        };
        assert_eq!(attach_once(&mut terminal, bridge, false).await.unwrap(), 0);
        let mut expected = vec![b'x'; OVERFLOW];
        expected.extend_from_slice(b"abc");
        assert!(*seen.lock().unwrap() == expected);
    }

    /// The wait for a closed bridge's exit code honors an exit signal.
    #[tokio::test(start_paused = true)]
    async fn a_signal_ends_the_wait_for_a_closed_bridge() {
        let (_tx, mut terminal, _) = piped_terminal();
        let (signal, signals) = TerminalSignals::injected();
        terminal.signals = signals;
        let bridge = fake_bridge(move |_, _, out| async move {
            // The output ends, but the call does not return.
            drop(out);
            tokio::time::sleep(Duration::from_secs(1)).await;
            signal.send(129).unwrap();
            std::future::pending::<()>().await;
            drop(signal);
            0
        });
        assert_eq!(
            attach_once(&mut terminal, bridge, false).await.unwrap(),
            129
        );
    }

    /// A connection lost after it took only the end of piped input (no
    /// data) is resumed, and the next connection gets the end again.
    #[tokio::test(start_paused = true)]
    async fn a_lost_end_of_input_is_sent_again() {
        let (tx, mut terminal, _) = piped_terminal();
        drop(tx);
        let ends = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ended = |exit: bool| {
            let ends = ends.clone();
            fake_bridge(move |_, mut input, mut out| async move {
                send(&mut out, S_READY, &[0]).await;
                let frame = attach::read_frame(&mut input).await.unwrap();
                assert_eq!(frame, Some((C_END_INPUT, vec![])));
                ends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if !exit {
                    return TRANSPORT_FAILURE;
                }
                send(&mut out, S_EXIT, &exit_payload(false, 3)).await;
                0
            })
        };
        let attach = attach_through(&mut terminal, vec![ended(false), ended(true)], true);
        let (result, opened) = tokio::time::timeout(Duration::from_secs(60), attach)
            .await
            .expect("the attach hung");
        assert_eq!(result.unwrap(), 3);
        assert_eq!(opened, 2);
        assert_eq!(ends.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// Piped stdin is data: a doubled Ctrl-\ and a trailing one are
    /// forwarded unchanged, before the end of input. A pipe client sends no
    /// size.
    #[tokio::test]
    async fn piped_input_is_forwarded_unchanged_and_then_ended() {
        let (tx, mut terminal, out) = piped_terminal();
        tx.send(vec![b'a', 0x1c, 0x1c, b'b']).unwrap();
        tx.send(vec![b'c', 0x1c]).unwrap();
        drop(tx);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let bridge = {
            let seen = seen.clone();
            fake_bridge(move |hello, mut input, mut out| async move {
                assert_eq!(
                    (hello["cols"].as_u64(), hello["rows"].as_u64()),
                    (Some(0), Some(0))
                );
                send(&mut out, S_READY, &[0]).await;
                loop {
                    match attach::read_frame(&mut input).await.unwrap() {
                        Some((C_INPUT, payload)) => seen.lock().unwrap().extend(payload),
                        Some((C_END_INPUT, _)) => break,
                        other => panic!("unexpected frame {other:?}"),
                    }
                }
                send(&mut out, S_EXIT, &exit_payload(false, 0)).await;
                0
            })
        };
        let (result, opened) = attach_through(&mut terminal, vec![bridge], true).await;
        assert_eq!(result.unwrap(), 0);
        assert_eq!(opened, 1);
        assert_eq!(*seen.lock().unwrap(), [b'a', 0x1c, 0x1c, b'b', b'c', 0x1c]);
        drop(terminal);
        assert!(out.bytes().is_empty());
    }

    /// A connection lost after piped input was handed to it is not resumed:
    /// how much of the input arrived is unknown.
    #[tokio::test(start_paused = true)]
    async fn a_loss_after_piped_input_fails_instead_of_reconnecting() {
        let (tx, mut terminal, _) = piped_terminal();
        tx.send(b"request\n".to_vec()).unwrap();
        let bridge = fake_bridge(|_, mut input, mut out| async move {
            send(&mut out, S_READY, &[0]).await;
            let frame = attach::read_frame(&mut input).await.unwrap();
            assert_eq!(frame, Some((C_INPUT, b"request\n".to_vec())));
            TRANSPORT_FAILURE
        });
        let (result, opened) = attach_through(&mut terminal, vec![bridge], false).await;
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("how much of it arrived is unknown"),
            "{error}"
        );
        assert_eq!(opened, 1);
    }

    /// A terminal shows remote output as a local attach does: without status
    /// queries, `--no-tty` line ends translated, and cleaned up after a
    /// command killed by a signal.
    #[tokio::test]
    async fn terminal_output_is_filtered_and_cleaned_up_after_a_killed_command() {
        let (_tx, rx) = mpsc::unbounded_channel();
        let out = attach::SharedOutput::default();
        let mut terminal = Terminal::for_test(rx, true, true, Box::new(out.clone()));
        let bridge = fake_bridge(|_, _, mut out| async move {
            send(&mut out, S_READY, &[0]).await;
            let mut payload = 0u64.to_be_bytes().to_vec();
            payload.extend_from_slice(b"a\x1b[6nb\n");
            send(&mut out, S_OUTPUT_OFFSET, &payload).await;
            send(&mut out, S_EXIT, &exit_payload(true, 137)).await;
            0
        });
        let (result, _) = attach_through(&mut terminal, vec![bridge], false).await;
        assert_eq!(result.unwrap(), 137);
        drop(terminal);
        assert_eq!(
            out.bytes(),
            [&b"ab\r\n"[..], attach::TERMINAL_CLEANUP].concat()
        );
    }

    #[tokio::test]
    async fn reconnect_wait_discards_input_and_recognizes_detach() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut input = TerminalInput::new(rx, true);
        let mut signals = TerminalSignals::none();
        tx.send(b"offline input\x1c".to_vec()).unwrap();
        assert_eq!(
            wait_reconnect(Duration::from_millis(50), &mut input, &mut signals).await,
            Wait::Retry
        );
        tx.send(b"x".to_vec()).unwrap();
        assert_eq!(input.next().await, InputEvent::Data(b"x".to_vec()));

        tx.send(vec![0x1c, 0x1c]).unwrap();
        assert_eq!(
            wait_reconnect(Duration::from_secs(1), &mut input, &mut signals).await,
            Wait::Detach
        );

        // After stdin's end the delay still runs out.
        drop(tx);
        assert_eq!(
            wait_reconnect(Duration::from_millis(1), &mut input, &mut signals).await,
            Wait::Retry
        );
    }

    /// The bridge's handshake with the worker: a worker that closes before it
    /// reads the hello (the write fails) or before its first frame is a
    /// close, not an error; a worker that answers is ready with that frame.
    #[tokio::test]
    async fn the_bridge_handshake_treats_an_early_close_as_closed() {
        use tokio::io::AsyncBufReadExt;
        let hello = b"{\"op\":\"attach\"}\n";
        let handshake = |socket: tokio::net::UnixStream, protocol: u8| async move {
            let mut socket = socket;
            let result = worker_handshake(&mut socket, hello, protocol);
            tokio::time::timeout(Duration::from_secs(30), result)
                .await
                .expect("the handshake hung")
                .unwrap()
        };
        // Closed before reading the hello, for both protocols.
        for protocol in [0, 1] {
            let (client, worker) = tokio::net::UnixStream::pair().unwrap();
            drop(worker);
            assert!(matches!(
                handshake(client, protocol).await,
                WorkerHandshake::Closed
            ));
        }
        // Read the hello, then closed without a frame, or answered.
        for answer in [None, Some(S_READY)] {
            let (client, worker) = tokio::net::UnixStream::pair().unwrap();
            let worker = tokio::spawn(async move {
                let mut worker = BufReader::new(worker);
                let mut line = String::new();
                worker.read_line(&mut line).await.unwrap();
                if let Some(tag) = answer {
                    attach::write_frame(worker.get_mut(), tag, &[])
                        .await
                        .unwrap();
                }
                line
            });
            let result = handshake(client, 1).await;
            assert_eq!(worker.await.unwrap().as_bytes(), hello);
            match (result, answer) {
                (WorkerHandshake::Closed, None) => {}
                (WorkerHandshake::Ready(Some((tag, _))), Some(answer)) => assert_eq!(tag, answer),
                _ => panic!("unexpected handshake result for {answer:?}"),
            }
        }
    }
}
