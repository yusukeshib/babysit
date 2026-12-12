use crate::attach::{
    self, C_INPUT, C_RESIZE, DetachFilter, RawGuard, S_DETACHED, S_ERROR, S_EXIT, S_OUTPUT,
    S_OUTPUT_OFFSET, S_READY,
};
use crate::control::Request;
use crate::pane::ExitInfo;
use crate::paths::Babysit;
use crate::session::{self, State};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::{IsTerminal, Write};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

pub const REMOTE_PROTOCOL: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
pub struct RemoteInfo {
    pub protocol: u32,
    pub version: String,
}

pub fn print_info() -> Result<()> {
    println!(
        "{}",
        serde_json::to_string(&RemoteInfo {
            protocol: REMOTE_PROTOCOL,
            version: env!("CARGO_PKG_VERSION").into(),
        })?
    );
    Ok(())
}

pub fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".into();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn remote_command(args: &[String]) -> String {
    remote_command_with_term(args, std::env::var("TERM").ok().as_deref())
}

fn remote_command_with_term(args: &[String], term: Option<&str>) -> String {
    let command = std::iter::once("babysit")
        .chain(args.iter().map(String::as_str))
        .map(shell_quote)
        .collect::<Vec<_>>()
        .join(" ");
    match term.filter(|value| !value.is_empty()) {
        Some(value) => format!("TERM={} {command}", shell_quote(value)),
        None => command,
    }
}

/// Whether a remote babysit command gets this process's stdin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteStdin {
    /// Relay stdin to the remote command (ssh's default).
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
        // Not a command this version knows: keep ssh's default.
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
        | C::List { .. }
        | C::Status { .. }
        | C::Log { .. }
        | C::Screenshot { .. }
        | C::Cat { .. }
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
        | C::Title { .. }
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
        | C::Config { .. } => Closed,
    }
}

/// The transport command for `host`: the `__tailnet-exec` helper for
/// `ts://<name>`, ssh otherwise. Both relay stdio and exit with the remote
/// babysit's code, or 255 on a transport failure. A command that does not
/// read stdin ([`remote_stdin`]) gets it from /dev/null and the transport
/// closes the remote stdin at once; otherwise stdin is inherited.
fn host_command(host: &str, args: &[String]) -> Result<Command> {
    let stdin = remote_stdin(args);
    let mut command = match host.strip_prefix("ts://") {
        Some(name) => tailnet_command(name, args, stdin)?,
        None => ssh_command(host, args, stdin)?,
    };
    match stdin {
        RemoteStdin::Forward => command.stdin(Stdio::inherit()),
        RemoteStdin::Closed => command.stdin(Stdio::null()),
    };
    Ok(command)
}

fn tailnet_command(name: &str, args: &[String], stdin: RemoteStdin) -> Result<Command> {
    if name.is_empty() || name.contains('/') || name.starts_with('-') {
        bail!("tailnet host must be `ts://<name>`");
    }
    #[cfg(feature = "tailnet")]
    {
        let mut command = Command::new(crate::tailnet::stable_exe());
        command.arg("__tailnet-exec").arg(name);
        if stdin == RemoteStdin::Closed {
            command.arg("--no-stdin");
        }
        command.arg("--").args(args);
        Ok(command)
    }
    #[cfg(not(feature = "tailnet"))]
    {
        let _ = (args, stdin);
        bail!("`ts://` hosts need babysit built with the tailnet feature");
    }
}

fn ssh_command(host: &str, args: &[String], stdin: RemoteStdin) -> Result<Command> {
    validate_host(host)?;
    let ssh = std::env::var_os("BABYSIT_SSH").unwrap_or_else(|| "ssh".into());
    let mut command = Command::new(ssh);
    command.arg("-T");
    if stdin == RemoteStdin::Closed {
        command.arg("-n");
    }
    command
        .arg("-o")
        .arg("ServerAliveInterval=3")
        .arg("-o")
        .arg("ServerAliveCountMax=2")
        .arg("-o")
        .arg("ConnectTimeout=5")
        .arg("--")
        .arg(host)
        .arg(remote_command(args));
    Ok(command)
}

fn validate_host(host: &str) -> Result<()> {
    if host.is_empty() || host.starts_with('-') {
        bail!("SSH host must be non-empty and must not begin with `-`");
    }
    Ok(())
}

pub async fn verify(host: &str) -> Result<RemoteInfo> {
    let mut command = host_command(host, &["__remote-info".into()])?;
    command.stdin(Stdio::null()).kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(20), command.output())
        .await
        .context("timed out checking remote babysit compatibility")?
        .context("starting the remote transport")?;
    if !output.status.success() {
        bail!(
            "remote compatibility check failed (exit {}): {}",
            output.status,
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

pub async fn proxy(host: &str, args: &[String]) -> Result<i32> {
    let status = host_command(host, args)?
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .await
        .context("starting the remote transport")?;
    Ok(status.code().unwrap_or(255))
}

/// The remote session's current raw-log size (`status --json` `output_bytes`),
/// for `attach --from-now`.
pub async fn output_end(host: &str, id: &str) -> Result<u64> {
    let args = vec![
        "status".into(),
        "--session".into(),
        id.into(),
        "--json".into(),
    ];
    let output = capture(host, &args).await?;
    if !output.status.success() {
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

pub async fn capture(host: &str, args: &[String]) -> Result<std::process::Output> {
    let mut command = host_command(host, args)?;
    command.stdin(Stdio::null()).kill_on_drop(true);
    tokio::time::timeout(Duration::from_secs(20), command.output())
        .await
        .context("timed out waiting for remote babysit")?
        .context("starting the remote transport")
}

/// After an ambiguous create transport failure, query the caller-chosen ID for
/// a bounded period. This never retries `run`, so it cannot duplicate work.
pub async fn confirm_session(host: &str, id: &str) -> Result<bool> {
    let args = vec![
        "status".into(),
        "--session".into(),
        id.into(),
        "--json".into(),
    ];
    for attempt in 0..10 {
        let output = capture(host, &args).await?;
        if output.status.success() {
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

    let connection = match attach::connect_retry(bs, &id).await {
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

    match connection {
        Some(mut socket) => {
            socket.write_all(hello.as_bytes()).await?;
            socket.flush().await?;
            let (mut socket_rd, mut socket_wr) = socket.into_split();
            let mut stdout = tokio::io::stdout();
            // Readiness (which carries the tty flag) comes from the bridge,
            // but only once the worker has read the hello: the client starts
            // sending input on S_READY, and supervisors before 0.24.7 dropped
            // input that arrived in the same read as the hello. The worker's
            // own S_READY (or, from a pre-protocol worker, its first frame)
            // marks that point. `read_frame` reads exactly one frame, so the
            // byte copy below continues at a frame boundary.
            if protocol >= 1 {
                let first = tokio::time::timeout(
                    attach::ATTACH_HANDSHAKE_TIMEOUT,
                    attach::read_frame(&mut socket_rd),
                )
                .await
                .context("the session did not acknowledge the attach")??;
                attach::write_frame(&mut stdout, S_READY, &ready_payload).await?;
                match first {
                    Some((S_READY, _)) => {}
                    Some((tag, payload)) => attach::write_frame(&mut stdout, tag, &payload).await?,
                    None => {
                        stdout.flush().await?;
                        return Ok(());
                    }
                }
            }
            let input =
                tokio::spawn(async move { tokio::io::copy(&mut stdin, &mut socket_wr).await });
            let output = tokio::io::copy(&mut socket_rd, &mut stdout).await;
            input.abort();
            output?;
            stdout.flush().await?;
            Ok(())
        }
        None => {
            let status = session::read_status(bs, &id).await?;
            let mut stdout = tokio::io::stdout();
            let path = bs.output_log_path(&id);
            if !replay_finished_log(&mut stdout, &path, since, protocol, &ready_payload).await? {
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
    }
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

fn spawn_bridge(host: &str, id: &str) -> Result<Child> {
    let args = vec!["__remote-bridge".into(), "--session".into(), id.into()];
    host_command(host, &args)?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .context("starting ssh attach bridge")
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

    fn show_waiting(&self, host: &str, id: &str, delay: Duration, visual: bool) {
        let phase = format!(
            "Reconnecting:    attempt {} in {:.2}s",
            self.attempt.saturating_add(1),
            delay.as_secs_f32()
        );
        if visual {
            write_reconnect_display(&self.render(host, id, &phase));
        } else {
            eprintln!(
                "babysit: connection to {host} lost ({}); reconnecting attempt {} in {:.2}s",
                self.latest_reason,
                self.attempt.saturating_add(1),
                delay.as_secs_f32()
            );
        }
    }

    fn show_connecting(&mut self, host: &str, id: &str, visual: bool) {
        self.attempt = self.attempt.saturating_add(1);
        if visual {
            let phase = format!("Reconnecting:    attempt {} in progress...", self.attempt);
            write_reconnect_display(&self.render(host, id, &phase));
        }
    }
}

fn write_reconnect_display(text: &str) {
    let mut out = std::io::stdout();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

fn clear_reconnect_display() {
    write_reconnect_display("\x1b[2J\x1b[H");
}

fn ready_uses_tty(payload: &[u8]) -> bool {
    payload.first().copied().unwrap_or(1) != 0
}

async fn reconnect_after_loss(
    status: &mut Option<ReconnectStatus>,
    target: ReconnectTarget<'_>,
    reason: String,
    last_offset: Option<u64>,
    delay: Duration,
    stdin_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    filter: &mut DetachFilter,
) -> Result<bool> {
    match status {
        Some(status) => status.update(reason, last_offset),
        None => *status = Some(ReconnectStatus::new(reason, last_offset)),
    }
    let status = status.as_mut().expect("reconnect status was initialized");
    status.show_waiting(target.host, target.id, delay, target.visual);
    if !target.interactive {
        tokio::time::sleep(delay).await;
    } else if wait_reconnect(delay, stdin_rx, filter).await? {
        if target.visual {
            clear_reconnect_display();
        }
        return Ok(true);
    }
    status.show_connecting(target.host, target.id, target.visual);
    Ok(false)
}

/// Attach to a remote session. `since`: start at this raw-log offset instead
/// of replaying the backlog (later reconnects resume from the last offset
/// either way).
pub async fn attach_in(host: &str, id: String, reconnect: bool, since: Option<u64>) -> Result<i32> {
    struct TerminalCleanup(bool);
    impl Drop for TerminalCleanup {
        fn drop(&mut self) {
            if self.0 {
                attach::restore_terminal_modes();
            }
        }
    }

    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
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

    // A human at a terminal must not have keystrokes typed while offline
    // replayed into the program, so those are dropped. Piped input (a line
    // protocol driven through attach) is data instead: keep it queued and
    // deliver it once connected.
    let interactive = std::io::stdin().is_terminal();
    let _raw = if interactive {
        RawGuard::enter().ok()
    } else {
        None
    };
    let mut winch = signal(SignalKind::window_change())?;
    let mut filter = DetachFilter::default();
    let mut cursor: Option<u64> = since;
    let mut resumable = true;
    let mut established_once = false;
    let mut delay = Duration::from_millis(250);
    let local_stdout_is_terminal = std::io::stdout().is_terminal();
    let mut visual_reconnect = false;
    let mut reconnect_status = None;
    let mut cleanup = TerminalCleanup(false);
    // stdin reached EOF: stop selecting on it (a closed channel is always
    // ready and would spin the loops below).
    let mut stdin_open = true;

    'reconnect: loop {
        let mut child = spawn_bridge(host, &id)?;
        let mut child_in = child.stdin.take().context("ssh stdin unavailable")?;
        let child_out = child.stdout.take().context("ssh stdout unavailable")?;
        let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
        let hello = serde_json::to_vec(&Request::Attach {
            cols,
            rows,
            since: cursor,
            protocol: REMOTE_PROTOCOL as u8,
        })?;
        child_in.write_all(&hello).await?;
        child_in.write_all(b"\n").await?;
        child_in.flush().await?;
        // Cancel-safe: stdin and timers win the selects below mid-frame.
        let mut reader = attach::FrameReader::new(BufReader::new(child_out));

        let ready = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                tokio::select! {
                    frame = reader.next() => match frame? {
                        Some((S_READY, payload)) => {
                            return Ok::<(u8, bool), std::io::Error>((1, ready_uses_tty(&payload)));
                        }
                        Some((S_ERROR, payload)) => {
                            return Err(std::io::Error::other(format!(
                                "remote attach failed: {}",
                                String::from_utf8_lossy(&payload)
                            )));
                        }
                        Some(_) => continue,
                        None => return Ok((0, true)),
                    },
                    chunk = stdin_rx.recv(), if interactive && stdin_open => {
                        match chunk {
                            Some(bytes) => {
                                let (_, detach) = filter.push(&bytes);
                                if detach { return Ok((2, true)); }
                            }
                            None => stdin_open = false,
                        }
                    }
                }
            }
        })
        .await;

        match ready {
            Ok(Ok((1, remote_tty))) => {
                established_once = true;
                cleanup.0 = true;
                delay = Duration::from_millis(250);
                visual_reconnect = local_stdout_is_terminal && remote_tty;
                if reconnect_status.take().is_some() && visual_reconnect {
                    clear_reconnect_display();
                }
                // The ready frame can win select while stdin chunks are already
                // queued. Drain them too: nothing typed before readiness may
                // leak into the resumed program, but detach must still work.
                if interactive && discard_queued_input(&mut stdin_rx, &mut filter) {
                    let _ = child.kill().await;
                    attach::restore_terminal_modes();
                    cleanup.0 = false;
                    return Ok(0);
                }
                if interactive {
                    filter.discard_pending();
                }
            }
            Ok(Ok((2, _))) => {
                let _ = child.kill().await;
                if reconnect_status.take().is_some() && visual_reconnect {
                    clear_reconnect_display();
                }
                attach::restore_terminal_modes();
                cleanup.0 = false;
                return Ok(0);
            }
            Ok(Ok(_)) => {
                let _ = child.kill().await;
                if !established_once {
                    bail!("SSH attach bridge closed before the remote session was ready");
                }
                if !reconnect {
                    bail!("remote attach transport disconnected");
                }
                if reconnect_after_loss(
                    &mut reconnect_status,
                    ReconnectTarget {
                        host,
                        id: &id,
                        visual: visual_reconnect,
                        interactive,
                    },
                    "SSH bridge closed before the attach handshake completed".into(),
                    cursor,
                    delay,
                    &mut stdin_rx,
                    &mut filter,
                )
                .await?
                {
                    attach::restore_terminal_modes();
                    cleanup.0 = false;
                    return Ok(0);
                }
                if visual_reconnect {
                    cursor = None;
                }
                delay = (delay * 2).min(Duration::from_secs(5));
                continue;
            }
            Ok(Err(error)) => {
                let _ = child.kill().await;
                if !established_once || !reconnect {
                    return Err(error.into());
                }
                if reconnect_after_loss(
                    &mut reconnect_status,
                    ReconnectTarget {
                        host,
                        id: &id,
                        visual: visual_reconnect,
                        interactive,
                    },
                    format!("attach handshake failed: {error}"),
                    cursor,
                    delay,
                    &mut stdin_rx,
                    &mut filter,
                )
                .await?
                {
                    attach::restore_terminal_modes();
                    cleanup.0 = false;
                    return Ok(0);
                }
                if visual_reconnect {
                    cursor = None;
                }
                delay = (delay * 2).min(Duration::from_secs(5));
                continue;
            }
            Err(_) => {
                let _ = child.kill().await;
                if !established_once {
                    bail!("timed out waiting for remote attach handshake");
                }
                if !reconnect {
                    bail!("remote attach transport timed out");
                }
                if reconnect_after_loss(
                    &mut reconnect_status,
                    ReconnectTarget {
                        host,
                        id: &id,
                        visual: visual_reconnect,
                        interactive,
                    },
                    "timed out waiting for the attach handshake".into(),
                    cursor,
                    delay,
                    &mut stdin_rx,
                    &mut filter,
                )
                .await?
                {
                    attach::restore_terminal_modes();
                    cleanup.0 = false;
                    return Ok(0);
                }
                if visual_reconnect {
                    cursor = None;
                }
                delay = (delay * 2).min(Duration::from_secs(5));
                continue;
            }
        }

        let escape_timeout = tokio::time::sleep(Duration::from_secs(24 * 60 * 60));
        tokio::pin!(escape_timeout);
        loop {
            tokio::select! {
                frame = reader.next() => match frame {
                    Ok(Some((S_OUTPUT_OFFSET, payload))) if payload.len() >= 8 => {
                        let start = u64::from_be_bytes(payload[..8].try_into().unwrap());
                        let bytes = &payload[8..];
                        let (skip, next) = match offset_frame_progress(cursor, start, bytes.len()) {
                            Ok(progress) => progress,
                            Err((expected, received)) => {
                                let _ = child.kill().await;
                                if !reconnect {
                                    bail!("remote output gap: expected offset {expected}, received {received}");
                                }
                                if reconnect_after_loss(
                                    &mut reconnect_status,
                                    ReconnectTarget {
                                        host,
                                        id: &id,
                                        visual: visual_reconnect,
                                        interactive,
                                    },
                                    format!(
                                        "remote output gap: expected offset {expected}, received {received}"
                                    ),
                                    cursor,
                                    delay,
                                    &mut stdin_rx,
                                    &mut filter,
                                )
                                .await?
                                {
                                    attach::restore_terminal_modes();
                                    cleanup.0 = false;
                                    return Ok(0);
                                }
                                if visual_reconnect {
                                    cursor = None;
                                }
                                delay = (delay * 2).min(Duration::from_secs(5));
                                continue 'reconnect;
                            }
                        };
                        std::io::stdout().write_all(&bytes[skip..])?;
                        std::io::stdout().flush()?;
                        cursor = Some(next);
                    }
                    Ok(Some((S_OUTPUT, payload))) => {
                        std::io::stdout().write_all(&payload)?;
                        std::io::stdout().flush()?;
                        cursor = None;
                        resumable = false;
                    }
                    Ok(Some((S_ERROR, payload))) => {
                        let _ = child.kill().await;
                        bail!("remote attach failed: {}", String::from_utf8_lossy(&payload));
                    }
                    Ok(Some((S_EXIT, payload))) => {
                        let _ = child.kill().await;
                        cleanup.0 = false;
                        return Ok(attach::parse_exit(&payload));
                    }
                    Ok(Some((S_DETACHED, _))) => {
                        let _ = child.kill().await;
                        attach::restore_terminal_modes();
                        cleanup.0 = false;
                        return Ok(0);
                    }
                    Ok(Some((S_READY, _))) | Ok(Some(_)) => {}
                    result @ (Ok(None) | Err(_)) => {
                        let _ = child.kill().await;
                        if !reconnect { bail!("remote attach transport disconnected"); }
                        if !resumable {
                            bail!("remote reconnect is unavailable for --view-cmd streams");
                        }
                        let reason = match result {
                            Ok(None) => "remote attach stream closed".into(),
                            Err(error) => format!("remote attach stream failed: {error}"),
                            _ => unreachable!(),
                        };
                        if reconnect_after_loss(
                            &mut reconnect_status,
                            ReconnectTarget {
                                host,
                                id: &id,
                                visual: visual_reconnect,
                                interactive,
                            },
                            reason,
                            cursor,
                            delay,
                            &mut stdin_rx,
                            &mut filter,
                        )
                        .await?
                        {
                            attach::restore_terminal_modes();
                            cleanup.0 = false;
                            return Ok(0);
                        }
                        if visual_reconnect {
                            cursor = None;
                        }
                        delay = (delay * 2).min(Duration::from_secs(5));
                        continue 'reconnect;
                    }
                },
                chunk = stdin_rx.recv(), if stdin_open => if let Some(bytes) = chunk {
                    let (forward, detach) = filter.push(&bytes);
                    if !forward.is_empty()
                        && let Err(error) = attach::write_frame(&mut child_in, C_INPUT, &forward).await
                    {
                        let _ = child.kill().await;
                        if !reconnect { bail!("remote attach transport disconnected"); }
                        if !resumable {
                            bail!("remote reconnect is unavailable for --view-cmd streams");
                        }
                        if reconnect_after_loss(
                            &mut reconnect_status,
                            ReconnectTarget {
                                host,
                                id: &id,
                                visual: visual_reconnect,
                                interactive,
                            },
                            format!("failed to send remote input: {error}"),
                            cursor,
                            delay,
                            &mut stdin_rx,
                            &mut filter,
                        )
                        .await?
                        {
                            attach::restore_terminal_modes();
                            cleanup.0 = false;
                            return Ok(0);
                        }
                        if visual_reconnect {
                            cursor = None;
                        }
                        delay = (delay * 2).min(Duration::from_secs(5));
                        continue 'reconnect;
                    }
                    if detach {
                        let _ = child.kill().await;
                        attach::restore_terminal_modes();
                        cleanup.0 = false;
                        return Ok(0);
                    }
                    if filter.has_partial_escape() {
                        escape_timeout.as_mut().reset(
                            tokio::time::Instant::now() + Duration::from_millis(10),
                        );
                    }
                } else {
                    stdin_open = false;
                },
                _ = &mut escape_timeout, if filter.has_partial_escape() => {
                    let forward = filter.flush_partial_escape();
                    if !forward.is_empty()
                        && let Err(error) = attach::write_frame(&mut child_in, C_INPUT, &forward).await
                    {
                        let _ = child.kill().await;
                        if !reconnect { bail!("remote attach transport disconnected"); }
                        if !resumable {
                            bail!("remote reconnect is unavailable for --view-cmd streams");
                        }
                        if reconnect_after_loss(
                            &mut reconnect_status,
                            ReconnectTarget {
                                host,
                                id: &id,
                                visual: visual_reconnect,
                                interactive,
                            },
                            format!("failed to flush remote input: {error}"),
                            cursor,
                            delay,
                            &mut stdin_rx,
                            &mut filter,
                        )
                        .await?
                        {
                            attach::restore_terminal_modes();
                            cleanup.0 = false;
                            return Ok(0);
                        }
                        if visual_reconnect {
                            cursor = None;
                        }
                        delay = (delay * 2).min(Duration::from_secs(5));
                        continue 'reconnect;
                    }
                },
                _ = winch.recv() => if let Ok((cols, rows)) = crossterm::terminal::size()
                    && let Err(error) = attach::write_frame(
                        &mut child_in,
                        C_RESIZE,
                        &attach::resize_payload(cols, rows),
                    )
                    .await
                {
                    let _ = child.kill().await;
                    if !reconnect { bail!("remote attach transport disconnected"); }
                    if !resumable {
                        bail!("remote reconnect is unavailable for --view-cmd streams");
                    }
                    if reconnect_after_loss(
                        &mut reconnect_status,
                        ReconnectTarget {
                            host,
                            id: &id,
                            visual: visual_reconnect,
                            interactive,
                        },
                        format!("failed to resize the remote terminal: {error}"),
                        cursor,
                        delay,
                        &mut stdin_rx,
                        &mut filter,
                    )
                    .await?
                    {
                        attach::restore_terminal_modes();
                        cleanup.0 = false;
                        return Ok(0);
                    }
                    if visual_reconnect {
                        cursor = None;
                    }
                    delay = (delay * 2).min(Duration::from_secs(5));
                    continue 'reconnect;
                }
            }
        }
    }
}

fn discard_queued_input(
    stdin_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    filter: &mut DetachFilter,
) -> bool {
    while let Ok(bytes) = stdin_rx.try_recv() {
        let (_, detach) = filter.push(&bytes);
        if detach {
            return true;
        }
    }
    false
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

async fn wait_reconnect(
    delay: Duration,
    stdin_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    filter: &mut DetachFilter,
) -> Result<bool> {
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = &mut sleep => {
                filter.discard_pending();
                return Ok(false);
            }
            chunk = stdin_rx.recv() => match chunk {
                Some(bytes) => {
                    let (_, detach) = filter.push(&bytes);
                    if detach { return Ok(true); }
                }
                // stdin closed: still wait out the delay.
                None => {
                    (&mut sleep).await;
                    filter.discard_pending();
                    return Ok(false);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn quotes_shell_arguments() {
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("hello world"), "'hello world'");
        assert_eq!(shell_quote("a'b;$HOME"), "'a'\\''b;$HOME'");
    }

    #[test]
    fn forwards_terminal_type_to_remote_commands() {
        let args = vec!["run".into(), "echo $TERM".into()];
        assert_eq!(
            remote_command_with_term(&args, Some("xterm-256color")),
            "TERM='xterm-256color' 'babysit' 'run' 'echo $TERM'"
        );
        assert_eq!(
            remote_command_with_term(&args, Some("x'; touch /tmp/nope; echo '")),
            "TERM='x'\\''; touch /tmp/nope; echo '\\''' 'babysit' 'run' 'echo $TERM'"
        );
        assert_eq!(
            remote_command_with_term(&args, None),
            "'babysit' 'run' 'echo $TERM'"
        );
        assert_eq!(
            remote_command_with_term(&args, Some("")),
            "'babysit' 'run' 'echo $TERM'"
        );
    }

    #[test]
    fn ssh_commands_bound_silent_connections_and_connection_attempts() {
        let command = ssh_command("devbox", &["status".into()], RemoteStdin::Forward).unwrap();
        let args = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert_eq!(
            &args[..7],
            [
                "-T",
                "-o",
                "ServerAliveInterval=3",
                "-o",
                "ServerAliveCountMax=2",
                "-o",
                "ConnectTimeout=5",
            ]
        );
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
            // Unknown to this version (or not parseable): ssh's default.
            (&["future-command"], Forward),
            (&[], Forward),
        ];
        for (args, expected) in cases {
            assert_eq!(remote_stdin(&argv(args)), *expected, "{args:?}");
        }
    }

    #[test]
    fn closed_stdin_transports_never_read_local_input() {
        let args = |command: &Command| {
            command
                .as_std()
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let list = host_command("devbox", &argv(&["list", "--json"])).unwrap();
        assert_eq!(args(&list)[..2], ["-T", "-n"]);
        let events = host_command("devbox", &argv(&["events"])).unwrap();
        assert!(!args(&events).iter().any(|arg| arg == "-n"));
        #[cfg(feature = "tailnet")]
        {
            let list = host_command("ts://box", &argv(&["list", "--json"])).unwrap();
            assert_eq!(
                args(&list)[..4],
                ["__tailnet-exec", "box", "--no-stdin", "--"]
            );
            let events = host_command("ts://box", &argv(&["events"])).unwrap();
            assert_eq!(args(&events)[..3], ["__tailnet-exec", "box", "--"]);
        }
    }

    #[test]
    fn validates_direct_ssh_destinations() {
        assert!(validate_host("user@host").is_ok());
        assert!(validate_host("ssh-alias").is_ok());
        assert!(validate_host("").is_err());
        assert!(validate_host("-oProxyCommand=bad").is_err());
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

    #[test]
    fn handshake_drain_discards_queued_input_and_honors_detach() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut filter = DetachFilter::default();
        tx.send(b"offline input".to_vec()).unwrap();
        assert!(!discard_queued_input(&mut rx, &mut filter));
        filter.discard_pending();
        let (forward, detached) = filter.push(b"x");
        assert_eq!(forward, b"x");
        assert!(!detached);

        tx.send(vec![0x1c, 0x1c]).unwrap();
        assert!(discard_queued_input(&mut rx, &mut filter));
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

    #[tokio::test]
    async fn reconnect_wait_discards_input_and_recognizes_detach() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut filter = DetachFilter::default();
        tx.send(b"offline input".to_vec()).unwrap();
        assert!(
            !wait_reconnect(Duration::from_millis(1), &mut rx, &mut filter)
                .await
                .unwrap()
        );
        let (forward, detached) = filter.push(b"x");
        assert_eq!(forward, b"x");
        assert!(!detached);

        tx.send(vec![0x1c, 0x1c]).unwrap();
        assert!(
            wait_reconnect(Duration::from_secs(1), &mut rx, &mut filter)
                .await
                .unwrap()
        );
    }
}
