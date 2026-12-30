use crate::attach;
use crate::control::{self, Handle, LoopMessage};
use crate::pane::{ExitInfo, OutputHub, Pane};
use crate::paths::Babysit;
use crate::session::{self, Meta, State, Status};
use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::{mpsc, oneshot, watch};

/// Environment variable that carries `run --env` values from the client to
/// the detached worker (JSON `[[name, value], ...]`). Passing them in the
/// environment rather than as argv keeps them out of `ps` for the session's
/// lifetime; a single variable keeps them out of the worker's own
/// environment (`HOME`, `PATH`). No process the worker starts sees it (see
/// [`child_command`]).
pub(crate) const WORKER_ENV_VAR: &str = "BABYSIT_WORKER_ENV";

/// A command for a process the worker starts other than through a PTY (a
/// `--no-tty` command, a `--view-cmd` formatter). It never inherits
/// [`WORKER_ENV_VAR`]. It does not inherit a descriptor that the worker's
/// caller handed down without close-on-exec either: the worker closes those
/// at startup ([`close_inherited_fds`]) or, when its binary did not, marks
/// them close-on-exec ([`cloexec_open_fds`]); on Linux the child also marks
/// every descriptor above stderr close-on-exec right before `exec`.
/// (portable-pty gives PTY commands the same: `Pane::spawn` removes the
/// variable and portable-pty closes the descriptors.)
pub(crate) fn child_command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    command.env_remove(WORKER_ENV_VAR);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: the closure makes one system call, which is
        // async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                cloexec_fds_above_stderr();
                Ok(())
            });
        }
    }
    command
}

/// Point stderr at /dev/null: the starter reads it only until the worker has
/// registered, and a write to a pipe nobody reads fails.
fn detach_stderr() {
    if let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") {
        use std::os::fd::AsRawFd;
        let _ = nix::unistd::dup2(null.as_raw_fd(), 2);
    }
}

/// What a worker that exited before registering wrote to stderr (its error,
/// such as "No space left on device"), as one line; `None` if nothing.
fn worker_error(stderr: impl std::io::Read) -> Option<String> {
    let mut text = Vec::new();
    // The worker has exited: this ends. Bounded in case of a noisy binary.
    let _ = std::io::Read::read_to_end(&mut stderr.take(16 * 1024), &mut text);
    let text = String::from_utf8_lossy(&text);
    let text = text
        .lines()
        .map(str::trim)
        // anyhow's chain: "Error: a", "Caused by:", "b" reads "a: b".
        .filter(|line| !line.is_empty() && *line != "Caused by:")
        .collect::<Vec<_>>()
        .join(": ");
    let text = text.strip_prefix("Error: ").unwrap_or(&text).trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Mark every descriptor above stderr close-on-exec with one
/// `close_range(CLOSE_RANGE_CLOEXEC)` call (Linux 5.11 and later; a no-op on
/// older kernels, which the worker's startup cleanup covers). Runs between
/// `fork` and `exec`, so it makes one system call and nothing else.
/// Descriptors the exec needs to report its own failure are already
/// close-on-exec, so they keep working.
#[cfg(target_os = "linux")]
fn cloexec_fds_above_stderr() {
    use nix::libc;
    const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;
    // SAFETY: close_range with CLOSE_RANGE_CLOEXEC only changes descriptor
    // flags.
    unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3 as libc::c_uint,
            libc::c_uint::MAX,
            CLOSE_RANGE_CLOEXEC,
        );
    }
}

/// The descriptors above stderr that this process has open, from `/dev/fd`
/// (Linux and macOS). Lists one entry per open descriptor, so the cost does
/// not depend on the descriptor limit. `None` if `/dev/fd` cannot be read.
fn open_fds_above_stderr() -> Option<Vec<std::os::fd::RawFd>> {
    let entries = std::fs::read_dir("/dev/fd").ok()?;
    let fds = entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter(|&fd| fd > 2)
        .collect();
    // The listing's own descriptor is among them; it is closed now that the
    // iterator is gone, so acting on it later only fails with EBADF.
    Some(fds)
}

/// Close every descriptor above stderr that this process inherited, so a
/// process that becomes the long-lived worker holds no pipe or lock its
/// caller handed down without close-on-exec (the caller would wait for EOF
/// on that pipe until the session ends), and neither do the processes the
/// worker starts. The `babysit` binary calls it first thing in `main` for a
/// worker invocation (`run --detached-id`). An embedder whose binary serves
/// as the supervisor (see
/// [`Babysit::with_supervisor_exe`](crate::Babysit::with_supervisor_exe))
/// should do the same before it starts a runtime; otherwise the worker keeps
/// those descriptors open and only marks them close-on-exec, so that its
/// commands do not inherit them.
///
/// It closes what `/dev/fd` lists (Linux and macOS, so both run the same
/// code). Where `/dev/fd` cannot be read (Linux without `/proc`), one
/// `close_range` call does it on Linux 5.11 and later.
///
/// # Safety
///
/// Call it while the process has a single thread and before anything opens
/// a descriptor it means to keep: it closes every descriptor above 2,
/// whoever owns it.
pub unsafe fn close_inherited_fds() {
    use nix::libc;
    match open_fds_above_stderr() {
        Some(fds) => {
            for fd in fds {
                // SAFETY: the caller guarantees that no descriptor above 2 is
                // in use; one that is already closed only fails.
                unsafe {
                    libc::close(fd);
                }
            }
        }
        #[cfg(target_os = "linux")]
        None => {
            // SAFETY: as above.
            unsafe {
                libc::syscall(
                    libc::SYS_close_range,
                    3 as libc::c_uint,
                    libc::c_uint::MAX,
                    0 as libc::c_uint,
                );
            }
        }
        #[cfg(not(target_os = "linux"))]
        None => {}
    }
}

/// Mark every open descriptor above stderr close-on-exec. The worker does
/// this once at startup in case its binary did not run
/// [`close_inherited_fds`] (an embedder's supervisor): the descriptors stay
/// open in the worker, but no command it starts inherits them. Unlike
/// closing, this is safe while other threads run: the worker's own
/// descriptors are close-on-exec already.
pub(crate) fn cloexec_open_fds() {
    use nix::libc;
    for fd in open_fds_above_stderr().unwrap_or_default() {
        // SAFETY: F_GETFD/F_SETFD only read and change descriptor flags; a
        // descriptor that is not open only fails.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
}

/// The note recorded when the command cannot be started. A launch that finds
/// it reports the launch as failed.
const START_FAILURE_NOTE: &str = "babysit: failed to start the command: ";

/// Make SIGPIPE harmless for a long-lived process (the worker, `serve`, an
/// attach client): a write to a pipe whose reader is gone then fails with
/// EPIPE instead of killing the process. A no-op handler (rather than
/// SIG_IGN) resets to the default action across exec, so commands started
/// from this process still get normal SIGPIPE behavior.
pub fn catch_sigpipe() {
    use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
    extern "C" fn ignore(_: nix::libc::c_int) {}
    let action = SigAction::new(
        SigHandler::Handler(ignore),
        SaFlags::SA_RESTART,
        SigSet::empty(),
    );
    // SAFETY: the handler does nothing, so it is async-signal-safe.
    let _ = unsafe { sigaction(Signal::SIGPIPE, &action) };
}

impl Babysit {
    /// Entry point for `babysit run` / `babysit -- …` / `babysit -d -- …`.
    ///
    /// Architecture (tmux-style): the wrapped command always runs under a
    /// headless *worker* process that owns the PTY, the control socket, and the
    /// output fan-out. Foreground terminals are just *clients* attached over the
    /// socket. `run` spawns the worker and (unless `-d`) attaches to it; `-d`
    /// spawns the worker and returns immediately.
    #[allow(clippy::too_many_arguments)] // top-level entry; each arg is a distinct flag
    pub async fn run(
        &self,
        cmd: Vec<String>,
        id: Option<String>,
        detach: bool,
        detached_id: Option<String>,
        no_tty: bool,
        timeout: Option<String>,
        idle_timeout: Option<String>,
        size: Option<String>,
        view_cmd: Option<String>,
        json: bool,
    ) -> Result<i32> {
        self.run_with_environment(
            cmd,
            id,
            detach,
            detached_id,
            no_tty,
            timeout,
            idle_timeout,
            size,
            view_cmd,
            json,
            None,
            Vec::new(),
            None,
            None,
            None,
        )
        .await
    }

    /// [`run`](Self::run) with a working directory, extra environment, a
    /// namespace and a title. `title` is normalized with
    /// [`session::normalize_title`]; one that is empty after normalization is
    /// an error. The title is written before the session's metadata, so a
    /// listed session already shows it.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_with_environment(
        &self,
        cmd: Vec<String>,
        id: Option<String>,
        detach: bool,
        detached_id: Option<String>,
        no_tty: bool,
        timeout: Option<String>,
        idle_timeout: Option<String>,
        size: Option<String>,
        view_cmd: Option<String>,
        json: bool,
        cwd: Option<PathBuf>,
        env: Vec<(String, String)>,
        namespace: Option<String>,
        parent: Option<String>,
        title: Option<String>,
    ) -> Result<i32> {
        if let Some(namespace) = &namespace {
            session::validate_namespace(namespace)?;
        }
        if let Some(parent) = &parent {
            session::validate_id(parent)?;
        }
        let title = title.as_deref().map(session::require_title).transpose()?;
        // Parse the inputs up front so a bad value errors before we spawn.
        // Use parse_timeout (not parse_duration) so `0`/`none`/`off`/`never`
        // mean "no timeout" here too, consistent with wait/expect/wait-idle —
        // otherwise `--timeout 0s` would auto-kill the command immediately.
        let timeout = timeout.as_deref().map(parse_timeout).transpose()?.flatten();
        let idle_timeout = idle_timeout
            .as_deref()
            .map(parse_timeout)
            .transpose()?
            .flatten();
        let size = size.as_deref().map(parse_size).transpose()?;
        anyhow::ensure!(!cmd.is_empty(), "no command to run");

        // We are the detached worker (re-exec'd with --detached-id): run the
        // headless server loop and never come back until the command exits.
        if let Some(worker_id) = detached_id {
            // The `babysit` binary closed inherited descriptors before its
            // runtime started; this covers a supervisor binary that did not,
            // so the commands started below do not inherit them.
            cloexec_open_fds();
            let mut env = env;
            if let Some(encoded) = std::env::var_os(WORKER_ENV_VAR) {
                let encoded = encoded
                    .into_string()
                    .map_err(|_| anyhow!("{WORKER_ENV_VAR} is not valid UTF-8"))?;
                let passed: Vec<(String, String)> = serde_json::from_str(&encoded)
                    .with_context(|| format!("parsing {WORKER_ENV_VAR}"))?;
                env.extend(passed);
            }
            if let Err(error) = session::claim_worker_id(self, &worker_id).await {
                // A full disk: start in the memory-backed spill directory.
                if !crate::spill::is_storage_full(&error) || self.spill_dir().is_none() {
                    return Err(error);
                }
                crate::spill::claim(self, &worker_id)
                    .await
                    .map_err(|spill_error| error.context(format!("{spill_error:#}")))?;
            }
            // Before the command starts, so it and all it starts share the
            // session's memory limit.
            if let Some(problem) = crate::memlimit::confine_worker(&worker_id) {
                let _ = session::write_note(self, &worker_id, &format!("babysit: {problem}")).await;
            }
            self.serve_worker(
                cmd,
                worker_id,
                !no_tty,
                timeout,
                idle_timeout,
                size,
                view_cmd,
                env,
                namespace,
                parent,
                title,
            )
            .await?;
            return Ok(0);
        }

        // Report a bad directory as such, not as a failure to start babysit.
        if let Some(cwd) = &cwd {
            let metadata = std::fs::metadata(cwd)
                .with_context(|| format!("working directory {}", cwd.display()))?;
            anyhow::ensure!(
                metadata.is_dir(),
                "working directory {} is not a directory",
                cwd.display()
            );
        }

        // A successful launch response must identify a registered worker.
        let session_id = session::make_id(self, id).await?;
        let mut worker = self.spawn_worker_process(
            &cmd,
            &session_id,
            no_tty,
            timeout,
            idle_timeout,
            size,
            view_cmd.as_deref(),
            cwd.as_deref(),
            &env,
            namespace.as_deref(),
            parent.as_deref(),
            title.as_deref(),
        )?;
        let registered = self.await_registration(&session_id, &mut worker).await;
        // The worker is our child until it exits: reap it, or a long-lived
        // embedder collects zombies that answer `kill(pid, 0)` and so look
        // like live owners.
        // Dropping the read end of its stderr is safe: a registered worker
        // has stopped writing to it.
        drop(worker.stderr.take());
        std::thread::spawn(move || {
            let _ = worker.wait();
        });
        registered?;
        if json {
            // Machine-readable: an agent captures `.id` without scraping prose.
            let mut out = std::io::stdout();
            let _ = writeln!(out, "{}", serde_json::json!({ "id": session_id }));
            let _ = out.flush();
        } else if self.is_cli() {
            print_banner(&session_id, &cmd.join(" "));
        }
        if detach {
            return Ok(0);
        }
        attach::attach_run(self, session_id).await
    }

    /// Wait until the worker has registered and either started the command or
    /// recorded that it could not, so a launch reports a command that cannot
    /// start (a typo, a missing or non-executable file) as a failure.
    async fn await_registration(&self, id: &str, worker: &mut std::process::Child) -> Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let exit = worker.try_wait()?;
            let registered = session::read_meta(self, id)
                .await
                .is_ok_and(|meta| meta.babysit_pid == worker.id());
            if registered
                && let Ok(status) = session::read_status(self, id).await
                && status.state != State::Starting
            {
                if status.state.is_terminal()
                    && let Some(note) = session::read_note(self, id).await
                    && let Some(cause) = note.strip_prefix(START_FAILURE_NOTE)
                {
                    anyhow::bail!("failed to start the command of session `{id}`: {cause}");
                }
                return Ok(());
            }
            if let Some(exit) = exit {
                // A worker that registered and then died without a start
                // failure (killed from outside, or by its own command right
                // after the spawn, before it recorded `running`) launched a
                // session that now shows as dead; the command may have run.
                // Report the session, as `wait` and `status` will.
                if registered {
                    return Ok(());
                }
                let cause = worker
                    .stderr
                    .take()
                    .and_then(worker_error)
                    .map(|cause| format!(": {cause}"))
                    .unwrap_or_default();
                anyhow::bail!(
                    "worker for session `{id}` exited before registering ({exit}){cause}"
                );
            }
            if tokio::time::Instant::now() >= deadline {
                anyhow::bail!(
                    "timed out waiting for session `{id}` to register; launch outcome is unknown"
                );
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The headless worker: owns the PTY + control socket, fans output out to
    /// attached clients, and supervises restarts until the command exits.
    ///
    /// Once the command runs, every way the session ends (natural exit,
    /// timeout, idle timeout, kill, a failed restart, a signal to the worker,
    /// a supervisor error) goes through [`finalize`](Self::finalize), which
    /// records the terminal state and tells attached clients.
    #[allow(clippy::too_many_arguments)] // supervisor loop; each arg is a distinct run flag
    async fn serve_worker(
        &self,
        cmd: Vec<String>,
        id: String,
        tty: bool,
        timeout: Option<Duration>,
        idle_timeout: Option<Duration>,
        size: Option<(u16, u16)>,
        view_cmd: Option<String>,
        mut env: Vec<(String, String)>,
        namespace: Option<String>,
        parent: Option<String>,
        title: Option<String>,
    ) -> Result<()> {
        // The worker writes to pipes whose reader can go away (a `--no-tty`
        // command's stdin, a `--view-cmd` formatter): that must fail the
        // write, not kill the supervisor. Embedders' workers get this too.
        catch_sigpipe();
        // Listen before the command starts, so a termination signal at any
        // point ends the session like `kill` instead of killing the worker.
        let mut signals = TerminationSignals::new()?;

        let meta = Meta {
            id: id.clone(),
            cmd: cmd.clone(),
            babysit_pid: std::process::id(),
            babysit_start: session::process_start_time(std::process::id()),
            started_at: Utc::now(),
            namespace: namespace.clone(),
            parent,
            // The worker runs in the command's directory (`spawn_worker_process`).
            cwd: std::env::current_dir().ok(),
        };
        // No terminal here (stdio is /dev/null); start at the requested size or
        // a sane default. Attached clients send their real size via a resize
        // frame.
        let (cols, rows) = size.unwrap_or((80, 24));
        let register = async || -> Result<()> {
            // Before meta: once a session is listed, its title is already there.
            if let Some(title) = &title {
                session::write_title(self, &id, title).await?;
            }
            session::write_meta_with_tty(self, &meta, tty, (cols, rows)).await?;
            session::write_status(self, &id, &Status::starting()).await
        };
        if let Err(error) = register().await {
            // The disk filled up after the claim: start over in the
            // memory-backed spill directory.
            if crate::spill::is_spilled(self, &id)
                || !crate::spill::is_storage_full(&error)
                || self.spill_dir().is_none()
            {
                return Err(error);
            }
            let _ = tokio::fs::remove_dir_all(self.disk_session_dir(&id)).await;
            crate::spill::claim(self, &id).await?;
            register().await?;
        }
        // Registered: the starter no longer reads our errors.
        detach_stderr();

        // Only the CLI exposes the session id to the wrapped command (so nested
        // `babysit` calls can omit -s). As a library, stay invisible: an
        // embedder's wrapped program (e.g. an LLM agent) must not see — and then
        // parrot — babysit's identity (`babysit attach -s …`).
        if self.is_cli() {
            env.push(("BABYSIT_SESSION_ID".into(), id.clone()));
            // Sessions started from inside this one join its namespace. Set it
            // explicitly: the worker's own environment may come from a client
            // that passed --namespace instead of the variable.
            if let Some(namespace) = namespace {
                env.push(("BABYSIT_NAMESPACE".into(), namespace));
            }
        }
        let spawner = Spawner {
            cmd,
            rows,
            cols,
            env,
            log_path: self.output_log_path(&id),
            hub: OutputHub::new(),
            tty,
        };
        // Say on the session which of its processes the kernel killed for
        // memory.
        let kills = crate::memlimit::KillWatch::new(&id);
        if let Some(kills) = kills.clone() {
            let (bs, id) = (self.clone(), id.clone());
            tokio::spawn(async move { kills.run(&bs, &id).await });
        }
        // A session in the spill directory moves to disk once it has room.
        let mover = crate::spill::Mover::start(self, &id, &spawner.hub);
        let pane = match spawner.spawn() {
            Ok(pane) => Arc::new(pane),
            Err(error) => {
                // The worker has no terminal: record why, with a shell-style
                // code, so the launch, `status`, `wait` and `list` report it
                // instead of a silent success.
                let _ =
                    session::write_note(self, &id, &format!("{START_FAILURE_NOTE}{error:#}")).await;
                session::write_status(
                    self,
                    &id,
                    &Status {
                        state: State::Exited,
                        child_pid: None,
                        exit_code: Some(spawn_failure_code(&error)),
                        last_change: Utc::now(),
                    },
                )
                .await?;
                return Err(error);
            }
        };

        let (action_tx, mut action_rx) = mpsc::unbounded_channel::<LoopMessage>();
        let (exit_tx, exit_rx) = watch::channel::<Option<ExitInfo>>(None);
        let (detach_tx, _detach_rx0) = watch::channel::<u64>(0);
        let detach_tx = Arc::new(detach_tx);
        let attached = Arc::new(AtomicUsize::new(0));
        let handle = Handle::new(
            self.clone(),
            id.clone(),
            pane.clone(),
            action_tx,
            spawner.hub.clone(),
            exit_rx,
            detach_tx,
            attached.clone(),
            view_cmd,
        );

        // From here on the command runs: every outcome goes through finalize.
        let end = if let Err(error) = write_running(self, &id, &pane).await {
            LoopEnd::failed(pane, "failed", error)
        } else if let Err(error) = control::serve(handle.clone()).await {
            // A bind/setup failure happens after the child and `running`
            // status exist. Finalize both instead of leaving a misleading
            // stale-running session.
            LoopEnd::failed(pane, "setup failed", error)
        } else {
            let limits = Limits {
                deadline: timeout.map(|d| tokio::time::Instant::now() + d),
                idle: idle_timeout,
            };
            self.supervise(
                &id,
                &spawner,
                &handle,
                pane,
                limits,
                &mut action_rx,
                &mut signals,
            )
            .await
        };
        self.finalize(
            &id,
            end,
            &spawner.hub,
            mover.as_ref(),
            kills.as_deref(),
            &mut action_rx,
            &exit_tx,
            &attached,
        )
        .await
    }

    /// Supervise the command until the session ends, serving restarts.
    #[allow(clippy::too_many_arguments)]
    async fn supervise(
        &self,
        id: &str,
        spawner: &Spawner,
        handle: &Handle,
        mut pane: Arc<Pane>,
        limits: Limits,
        action_rx: &mut mpsc::UnboundedReceiver<LoopMessage>,
        signals: &mut TerminationSignals,
    ) -> LoopEnd {
        // Optional inactivity watchdog: poll the pane's idle time and kill once
        // it exceeds the limit. Polled (rather than event-driven) since output
        // arrives on a blocking reader thread.
        let idle_limit_ms = limits.idle.map(|d| d.as_millis() as u64);
        let mut idle_tick =
            idle_limit_ms.map(|_| tokio::time::interval(Duration::from_millis(500)));

        loop {
            // Arm the exit wakeup, then check for an exit that already
            // happened: a termination attempt that failed (and was answered
            // with an error) may have consumed the wait thread's wakeup, and
            // without this check the session would stay `running` forever.
            let exit_notify = pane.exit_notify.clone();
            let exited = exit_notify.notified();
            tokio::pin!(exited);
            exited.as_mut().enable();
            if let Some(info) = pane.exit_info() {
                return LoopEnd::new(pane, Some(info), false);
            }
            tokio::select! {
                // The optional `--timeout` deadline ends the loop.
                _ = async {
                    match limits.deadline {
                        Some(t) => tokio::time::sleep_until(t).await,
                        None => std::future::pending::<()>().await,
                    }
                } => return LoopEnd::terminate(pane).await,
                _ = async {
                    match idle_tick.as_mut() {
                        Some(t) => { t.tick().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if let Some(limit) = idle_limit_ms
                        && pane.idle_ms() >= limit
                    {
                        return LoopEnd::terminate(pane).await;
                    }
                }
                // SIGTERM, SIGINT or SIGHUP to the worker: end like `kill`.
                _ = signals.recv() => return LoopEnd::terminate(pane).await,
                Some(msg) = action_rx.recv() => match msg {
                    LoopMessage::Restart { reply } => {
                        match self.restart_command(id, spawner, handle, &pane).await {
                            Ok(new_pane) => {
                                let _ = reply.send(Ok(serde_json::json!({
                                    "restart": "done",
                                    "child_pid": new_pane.pid,
                                })));
                                pane = new_pane;
                            }
                            // The old command could not be confirmed gone; it
                            // stays supervised, as after a failed kill.
                            Err(RestartError::Terminate(error)) => {
                                let _ = reply.send(Err(format!("{error:#}")));
                            }
                            Err(RestartError::Fatal(pane, error)) => {
                                let _ = reply.send(Err(format!("{error:#}")));
                                return LoopEnd::failed(pane, "failed", error);
                            }
                        }
                    }
                    LoopMessage::Kill { reply, response_flushed } => {
                        match terminate_pane(&pane).await {
                            Ok(termination) => {
                                let mut end = LoopEnd::new(
                                    pane,
                                    Some(termination.info),
                                    termination.signal_sent,
                                );
                                end.kill = Some(KillRequest {
                                    reply,
                                    response_flushed,
                                    termination,
                                });
                                return end;
                            }
                            Err(error) => {
                                let _ = reply.send(Err(format!("{error:#}")));
                            }
                        }
                    }
                },
                _ = &mut exited => {
                    let info = pane.exit_info();
                    return LoopEnd::new(pane, info, false);
                }
            }
        }
    }

    /// Replace the command with a fresh instance of it.
    async fn restart_command(
        &self,
        id: &str,
        spawner: &Spawner,
        handle: &Handle,
        old: &Arc<Pane>,
    ) -> std::result::Result<Arc<Pane>, RestartError> {
        terminate_pane(old)
            .await
            .context("stopping the command for the restart")
            .map_err(RestartError::Terminate)?;
        // The old command's last output goes to the log and to clients before
        // the new command's first.
        drain_output(old, &mut false).await;
        let new = match spawner.spawn() {
            Ok(pane) => Arc::new(pane),
            Err(error) => {
                return Err(RestartError::Fatal(
                    old.clone(),
                    error.context("restarting the command"),
                ));
            }
        };
        handle.replace_cmd_pane(new.clone()).await;
        if let Err(error) = write_running(self, id, &new).await {
            return Err(RestartError::Fatal(new, error));
        }
        Ok(new)
    }

    /// End the session: record the terminal state (best effort), answer
    /// pending lifecycle requests, tell attached clients the exit code, and
    /// remove the control socket. A supervisor failure is recorded as a note
    /// with `killed` and exit code 1, and returned.
    #[allow(clippy::too_many_arguments)]
    async fn finalize(
        &self,
        id: &str,
        end: LoopEnd,
        hub: &Arc<OutputHub>,
        mover: Option<&crate::spill::Mover>,
        kills: Option<&crate::memlimit::KillWatch>,
        action_rx: &mut mpsc::UnboundedReceiver<LoopMessage>,
        exit_tx: &watch::Sender<Option<ExitInfo>>,
        attached: &AtomicUsize,
    ) -> Result<()> {
        let LoopEnd {
            pane,
            mut info,
            termination_requested,
            kill,
            failure,
        } = end;
        // Take no more lifecycle requests. Queued ones are answered below;
        // later ones cannot be queued, and `dispatch` reports that the
        // session finished.
        action_rx.close();

        // What went wrong in the supervisor, for the note.
        let mut problems = Vec::new();
        if let Some((what, error)) = &failure {
            problems.push(format!("{what}: {error:#}"));
            // Never leave the command running without a supervisor.
            match terminate_pane(&pane).await {
                Ok(termination) => info = info.or(Some(termination.info)),
                Err(error) => problems.push(format!("failed to stop the command: {error:#}")),
            }
        }

        // A terminal state is a promise that the log is complete: readers that
        // observe it (`wait`, `events`, remote clients) read the log next.
        drain_output(&pane, &mut false).await;
        if let Some(mover) = mover {
            mover.before_finish().await;
        }
        // The command itself may have been the process the kernel killed.
        if let Some(kills) = kills {
            kills.check(self, id).await;
        }
        // A log that could not be completed says so before the terminal state.
        if let Some(problem) = hub.finish_capture().await {
            let _ = session::write_note(self, id, &format!("babysit: {problem}")).await;
        }
        let (state, exit_code) = if failure.is_some() {
            // A supervisor failure, whatever the command's own exit was.
            (State::Killed, Some(1))
        } else {
            let signaled = info.map(|i| i.signaled).unwrap_or(true);
            let state = if termination_requested || signaled {
                State::Killed
            } else {
                State::Exited
            };
            (state, info.and_then(|i| i.code))
        };
        // The detached supervisor has no terminal, so record the cause where
        // `status`, `list`, and `events` report it (the note), before the
        // terminal state that readers act on.
        let note = |problems: &[String]| format!("babysit supervisor {}", problems.join("; "));
        if !problems.is_empty() {
            let _ = session::write_note(self, id, &note(&problems)).await;
        }
        let status = Status {
            state,
            child_pid: None,
            exit_code,
            last_change: Utc::now(),
        };
        if let Err(error) = session::write_status(self, id, &status).await {
            if problems.is_empty() {
                problems.push("failed".into());
            }
            problems.push(format!("failed to record the final state: {error:#}"));
            let _ = session::write_note(self, id, &note(&problems)).await;
        }

        let mut flushed = Vec::new();
        if let Some(kill) = kill {
            let response = if kill.termination.signal_sent {
                Ok(serde_json::json!({
                    "killed": true,
                    "confirmed": true,
                    "escalated": kill.termination.escalated,
                    "state": state,
                    "exit_code": exit_code,
                }))
            } else {
                Err("session exited before kill could be applied".into())
            };
            let _ = kill.reply.send(response);
            flushed.push(kill.response_flushed);
        }
        while let Some(msg) = action_rx.recv().await {
            match msg {
                LoopMessage::Kill {
                    reply,
                    response_flushed,
                } => {
                    let _ = reply.send(Err(control::finished_before("kill", state)));
                    flushed.push(response_flushed);
                }
                LoopMessage::Restart { reply } => {
                    let _ = reply.send(Err(control::finished_before("restart", state)));
                }
            }
        }

        // The final output already reached the log and attached clients' queues;
        // now tell attached clients the exit code.
        let _ = exit_tx.send(Some(info.unwrap_or(ExitInfo {
            code: None,
            signaled: true,
        })));

        // Wait (bounded) for responses to be written and for attached clients
        // to flush the remaining output and the exit frame and disconnect, so
        // neither is cut off by the worker exiting. The on-disk log already
        // has everything regardless.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let _ = tokio::time::timeout_at(deadline, async {
            for response in flushed {
                let _ = response.await;
            }
        })
        .await;
        while attached.load(Ordering::SeqCst) > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        control::cleanup(self, id);
        if let Some(mover) = mover {
            mover.after_finish().await;
        }
        match failure {
            Some((_, error)) => Err(error),
            None => Ok(()),
        }
    }

    /// Re-exec babysit as a detached worker that supervises `cmd` in the
    /// background. The worker gets its own session (setsid) so it survives the
    /// parent and the user's shell exiting, and its stdio is detached to
    /// /dev/null (output is captured to the log and fanned out to attached
    /// clients). The chosen `id` is handed down via `--detached-id`, and the
    /// state root via `--root`, so the worker reconstructs THIS context without
    /// reading the environment. Every value uses the `--flag=value` form, so a
    /// value that starts with `-` is never parsed as a flag; `env` travels in
    /// [`WORKER_ENV_VAR`], not in argv.
    #[allow(clippy::too_many_arguments)] // re-exec builder; mirrors run()'s flags
    fn spawn_worker_process(
        &self,
        cmd: &[String],
        id: &str,
        no_tty: bool,
        timeout: Option<Duration>,
        idle_timeout: Option<Duration>,
        size: Option<(u16, u16)>,
        view_cmd: Option<&str>,
        cwd: Option<&std::path::Path>,
        env: &[(String, String)],
        namespace: Option<&str>,
        parent: Option<&str>,
        title: Option<&str>,
    ) -> Result<std::process::Child> {
        use std::process::{Command, Stdio};

        let exe = self.supervisor_exe()?;
        // The worker starts in `cwd`: a relative root must still name the
        // directory this context uses.
        let root = std::path::absolute(self.root()).context("resolving the state root")?;
        let mut root_arg = std::ffi::OsString::from("--root=");
        root_arg.push(root);
        let mut command = Command::new(&exe);
        command
            .arg("run")
            .arg(format!("--detached-id={id}"))
            .arg(root_arg);
        if let Some(namespace) = namespace {
            command.arg(format!("--namespace={namespace}"));
        }
        if let Some(parent) = parent {
            command.arg(format!("--parent={parent}"));
        }
        if let Some(title) = title {
            command.arg(format!("--title={title}"));
        }
        if no_tty {
            command.arg("--no-tty");
        }
        if let Some(d) = timeout {
            // Pass milliseconds so a sub-second timeout isn't truncated to 0s
            // when re-exec'd into the worker.
            command.arg(format!("--timeout={}ms", d.as_millis()));
        }
        if let Some(d) = idle_timeout {
            command.arg(format!("--idle-timeout={}ms", d.as_millis()));
        }
        if let Some((c, r)) = size {
            command.arg(format!("--size={c}x{r}"));
        }
        if let Some(v) = view_cmd {
            command.arg(format!("--view-cmd={v}"));
        }
        if env.is_empty() {
            command.env_remove(WORKER_ENV_VAR);
        } else {
            command.env(WORKER_ENV_VAR, serde_json::to_string(env)?);
        }
        command.arg("--").args(cmd);
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            // Until it registers, the worker's errors (a full disk, an
            // unwritable state directory) go to the starter, which reports
            // them; then the worker points stderr at /dev/null
            // (`detach_stderr`).
            .stderr(Stdio::piped());

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // New session: detach from the controlling terminal and the
            // parent's process group so the worker isn't killed when the shell
            // exits or sends Ctrl-C to the foreground group.
            unsafe {
                command.pre_exec(|| {
                    nix::unistd::setsid()
                        .map_err(|e| std::io::Error::from_raw_os_error(e as i32))?;
                    // The worker outlives this process: it must not hold
                    // a descriptor the caller handed down to us. One call
                    // on Linux; elsewhere the worker closes them itself at
                    // startup (`close_inherited_fds`).
                    #[cfg(target_os = "linux")]
                    cloexec_fds_above_stderr();
                    Ok(())
                });
            }
        }

        command
            .spawn()
            .with_context(|| format!("spawning detached babysit worker {}", exe.display()))
    }

    /// Resolve the executable to re-exec as the detached worker supervisor.
    ///
    /// Precedence:
    ///   1. an explicit [`with_supervisor_exe`](crate::Babysit::with_supervisor_exe)
    ///      override (the embedder knows a stable path);
    ///   2. on Linux, `/proc/self/exe` — the kernel keeps this pointing at the
    ///      running image's inode even after the on-disk binary is replaced
    ///      (upgrade) or unlinked (`nix gc`), so a long-lived supervisor can
    ///      still re-exec itself; and it execs the right inode for free;
    ///   3. `current_exe()` everywhere else (and if `/proc/self/exe` is absent,
    ///      e.g. /proc not mounted).
    fn supervisor_exe(&self) -> Result<PathBuf> {
        if let Some(p) = self.supervisor_override() {
            return Ok(p.to_path_buf());
        }
        #[cfg(target_os = "linux")]
        {
            let proc_self = PathBuf::from("/proc/self/exe");
            if proc_self.exists() {
                return Ok(proc_self);
            }
        }
        std::env::current_exe().context("locating the babysit executable")
    }
}

/// Starts the wrapped command, initially and on every restart.
struct Spawner {
    cmd: Vec<String>,
    rows: u16,
    cols: u16,
    env: Vec<(String, String)>,
    log_path: PathBuf,
    /// Output fan-out shared by every instance of the command.
    hub: Arc<OutputHub>,
    tty: bool,
}

impl Spawner {
    fn spawn(&self) -> Result<Pane> {
        // Only the worker is to be spared, not the command it starts.
        crate::memlimit::keep_worker(false);
        let pane = Pane::spawn(
            &self.cmd,
            self.rows,
            self.cols,
            &self.env,
            Some(&self.log_path),
            self.hub.clone(),
            self.tty,
        );
        crate::memlimit::keep_worker(true);
        pane
    }
}

/// The `--timeout` deadline and `--idle-timeout` limit.
struct Limits {
    deadline: Option<tokio::time::Instant>,
    idle: Option<Duration>,
}

/// A kill request that ended the session; answered once the terminal state
/// is recorded.
struct KillRequest {
    reply: oneshot::Sender<std::result::Result<serde_json::Value, String>>,
    response_flushed: oneshot::Receiver<()>,
    termination: Termination,
}

/// How the supervision loop ended, for [`Babysit::finalize`].
struct LoopEnd {
    /// The command instance the session ended with.
    pane: Arc<Pane>,
    info: Option<ExitInfo>,
    /// babysit signaled the command (kill, a timeout, a signal to the worker).
    termination_requested: bool,
    kill: Option<KillRequest>,
    /// A supervisor failure: what failed ("failed", "setup failed") and why.
    failure: Option<(&'static str, anyhow::Error)>,
}

impl LoopEnd {
    fn new(pane: Arc<Pane>, info: Option<ExitInfo>, termination_requested: bool) -> Self {
        Self {
            pane,
            info,
            termination_requested,
            kill: None,
            failure: None,
        }
    }

    fn failed(pane: Arc<Pane>, what: &'static str, error: anyhow::Error) -> Self {
        let info = pane.exit_info();
        Self {
            failure: Some((what, error)),
            ..Self::new(pane, info, true)
        }
    }

    /// Terminate the command (a timeout, an idle timeout, a signal to the
    /// worker) and end the session.
    async fn terminate(pane: Arc<Pane>) -> Self {
        match terminate_pane(&pane).await {
            Ok(termination) => Self::new(pane, Some(termination.info), termination.signal_sent),
            Err(error) => Self::failed(pane, "failed", error.context("stopping the command")),
        }
    }
}

enum RestartError {
    /// The old command could not be stopped; it is still supervised.
    Terminate(anyhow::Error),
    /// The session cannot go on; the pane is the one to finalize.
    Fatal(Arc<Pane>, anyhow::Error),
}

/// SIGTERM, SIGINT and SIGHUP to the worker, which end the session like
/// `kill`. Without handlers they would kill the worker and leave the command
/// running unsupervised with no terminal state recorded.
struct TerminationSignals {
    terminate: Signal,
    interrupt: Signal,
    hangup: Signal,
}

impl TerminationSignals {
    fn new() -> Result<Self> {
        let listen = |kind| signal(kind).context("installing signal handlers");
        Ok(Self {
            terminate: listen(SignalKind::terminate())?,
            interrupt: listen(SignalKind::interrupt())?,
            hangup: listen(SignalKind::hangup())?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.terminate.recv() => {}
            _ = self.interrupt.recv() => {}
            _ = self.hangup.recv() => {}
        }
    }
}

async fn write_running(bs: &Babysit, id: &str, pane: &Pane) -> Result<()> {
    session::write_status(
        bs,
        id,
        &Status {
            state: State::Running,
            child_pid: pane.pid,
            exit_code: None,
            last_change: Utc::now(),
        },
    )
    .await
    .context("recording the running state")
}

/// The shell's exit code for a command that could not be started: 127 when
/// it was not found, 126 when it is not executable, 1 otherwise. Only a
/// failure of the start itself is classified: babysit's own setup failing
/// (the log or the PTY could not be opened) is 1 even when its cause is a
/// missing file or a denied permission.
fn spawn_failure_code(error: &anyhow::Error) -> i32 {
    if error.downcast_ref::<crate::pane::StartError>().is_none() {
        return 1;
    }
    for cause in error.chain() {
        if let Some(error) = cause.downcast_ref::<std::io::Error>() {
            match error.kind() {
                std::io::ErrorKind::NotFound => return 127,
                std::io::ErrorKind::PermissionDenied => return 126,
                _ if error.raw_os_error() == Some(nix::libc::ENOEXEC) => return 126,
                _ => {}
            }
        }
    }
    // portable-pty resolves the program itself and reports in prose.
    let text = format!("{error:#}");
    if text.contains("is not executable") || text.contains("is a directory") {
        126
    } else if text.contains("does not exist")
        || text.contains("doesn't exist")
        || text.contains("No viable candidates")
    {
        127
    } else {
        1
    }
}

#[derive(Debug, Clone, Copy)]
struct Termination {
    info: ExitInfo,
    signal_sent: bool,
    escalated: bool,
}

/// Terminate a pane with confirmation. A graceful SIGHUP keeps interactive
/// programs able to clean up; stubborn process-group members are escalated to
/// SIGKILL. Success means both the direct child and its isolated process group
/// are gone, not merely that a signal syscall accepted the request.
async fn terminate_pane(pane: &Arc<Pane>) -> Result<Termination> {
    if let Some(info) = pane.exit_info() {
        if !pane.process_group_alive()? {
            return Ok(Termination {
                info,
                signal_sent: false,
                escalated: false,
            });
        }
        // The leader exited before this request, but members of its process
        // group remain. They still need forced cleanup.
        pane.force_kill()
            .context("cleaning up remaining process-group members")?;
        wait_for_process_group_exit(pane, Duration::from_secs(2)).await?;
        return Ok(Termination {
            info,
            signal_sent: true,
            escalated: true,
        });
    }

    pane.kill().context("requesting graceful termination")?;
    let graceful_info = wait_for_pane_exit(pane, Duration::from_millis(300)).await;
    if let Some(info) = graceful_info
        && !pane.process_group_alive()?
    {
        return Ok(Termination {
            info,
            signal_sent: true,
            escalated: false,
        });
    }

    // The direct child may already be gone while process-group members remain.
    // Always escalate the still-live group before confirming.
    pane.force_kill().context("escalating termination")?;
    let info = match graceful_info {
        Some(info) => info,
        None => wait_for_pane_exit(pane, Duration::from_secs(2))
            .await
            .ok_or_else(|| anyhow!("process did not exit after SIGKILL"))?,
    };
    wait_for_process_group_exit(pane, Duration::from_secs(2)).await?;
    Ok(Termination {
        info,
        signal_sent: true,
        escalated: true,
    })
}

/// Wait for the reader threads to write the final PTY output to the log,
/// bounded so a lingering PTY holder (a background grandchild) cannot wedge
/// shutdown. The reader's completion permit can be consumed only once.
async fn drain_output(pane: &Pane, drained: &mut bool) {
    if *drained {
        return;
    }
    let _ = tokio::time::timeout(Duration::from_millis(500), pane.reader_done.notified()).await;
    *drained = true;
}

/// Wait for exit without losing a notification that races the initial status
/// check. The wait thread also leaves a Notify permit armed, but checking both
/// sides makes this safe if that implementation detail changes.
async fn wait_for_pane_exit(pane: &Arc<Pane>, timeout: Duration) -> Option<ExitInfo> {
    if let Some(info) = pane.exit_info() {
        return Some(info);
    }
    let notified = pane.exit_notify.notified();
    tokio::pin!(notified);
    if let Some(info) = pane.exit_info() {
        return Some(info);
    }
    let _ = tokio::time::timeout(timeout, &mut notified).await;
    pane.exit_info()
}

async fn wait_for_process_group_exit(pane: &Arc<Pane>, timeout: Duration) -> Result<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    while pane.process_group_alive()? {
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!("process group still exists after SIGKILL"));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

/// Print the session-id banner to the user's terminal.
fn print_banner(id: &str, cmd_title: &str) {
    let (on, off) = if std::io::stdout().is_terminal() {
        ("\x1b[1;36m", "\x1b[0m")
    } else {
        ("", "")
    };
    // Best effort: the foreground form catches SIGPIPE, and a closed stdout
    // must not panic here.
    let mut out = std::io::stdout();
    let _ = writeln!(out, "babysit session {on}{id}{off}: {cmd_title}");
    let _ = writeln!(out, "  babysit log -s {on}{id}{off} --tail 200");
    let _ = writeln!(out, "  babysit attach -s {on}{id}{off}");
    let _ = out.flush();
}

/// Parse a `--timeout` value into an optional deadline. The sentinels `0`,
/// `none`, `off`, `never` (and the empty string) mean "no timeout" and yield
/// `None`; everything else parses as a normal duration. A zero duration
/// (e.g. `0s`) is also treated as "no timeout".
pub fn parse_timeout(s: &str) -> Result<Option<Duration>> {
    let t = s.trim();
    if t.is_empty() || matches!(t.to_ascii_lowercase().as_str(), "none" | "off" | "never") {
        return Ok(None);
    }
    let d = parse_duration(t)?;
    Ok(if d.is_zero() { None } else { Some(d) })
}

/// The longest duration [`parse_duration`] accepts: 100 years. Longer values
/// are not meaningful as timeouts or ages, and adding them to `Instant::now()`
/// or `Utc::now()` can overflow.
const MAX_DURATION: Duration = Duration::from_secs(100 * 366 * 86_400);

/// Parse a human duration like `500ms`, `30s`, `10m`, `2h`, `1d`, or a bare
/// number of seconds, into a `Duration`. Values above 100 years are rejected.
pub fn parse_duration(s: &str) -> Result<Duration> {
    let d = parse_duration_unbounded(s)?;
    if d > MAX_DURATION {
        return Err(anyhow!(
            "duration `{}` is too long (max 100 years)",
            s.trim()
        ));
    }
    Ok(d)
}

/// Parse a polling interval (`list --watch --interval`, `events --interval`):
/// a [`parse_duration`] that must not be zero.
pub fn parse_interval(s: &str) -> Result<Duration> {
    let d = parse_duration(s)?;
    if d.is_zero() {
        return Err(anyhow!("interval must be greater than zero"));
    }
    Ok(d)
}

fn parse_duration_unbounded(s: &str) -> Result<Duration> {
    let s = s.trim();
    if s.is_empty() {
        return Err(anyhow!("empty duration"));
    }
    // Milliseconds first, since `ms` ends in `s` and would otherwise be read
    // as seconds.
    if let Some(num) = s.strip_suffix("ms").or_else(|| s.strip_suffix("MS")) {
        let n: u64 = num
            .trim()
            .parse()
            .map_err(|_| anyhow!("invalid duration `{s}` (use e.g. 500ms, 30s, 10m, 2h)"))?;
        return Ok(Duration::from_millis(n));
    }
    let (num, unit_secs) = match s.as_bytes()[s.len() - 1] {
        b's' | b'S' => (&s[..s.len() - 1], 1u64),
        b'm' | b'M' => (&s[..s.len() - 1], 60),
        b'h' | b'H' => (&s[..s.len() - 1], 3600),
        b'd' | b'D' => (&s[..s.len() - 1], 86400),
        _ => (s, 1),
    };
    let n: u64 = num
        .trim()
        .parse()
        .map_err(|_| anyhow!("invalid duration `{s}` (use e.g. 500ms, 30s, 10m, 2h)"))?;
    let secs = n
        .checked_mul(unit_secs)
        .ok_or_else(|| anyhow!("duration `{s}` is too long (max 100 years)"))?;
    Ok(Duration::from_secs(secs))
}

/// Parse a `COLSxROWS` geometry string like `120x40` into `(cols, rows)`.
pub fn parse_size(s: &str) -> Result<(u16, u16)> {
    let (c, r) = s
        .split_once(['x', 'X'])
        .ok_or_else(|| anyhow!("invalid size `{s}` (use COLSxROWS, e.g. 120x40)"))?;
    let cols: u16 = c
        .trim()
        .parse()
        .map_err(|_| anyhow!("invalid columns in `{s}`"))?;
    let rows: u16 = r
        .trim()
        .parse()
        .map_err(|_| anyhow!("invalid rows in `{s}`"))?;
    if cols == 0 || rows == 0 {
        return Err(anyhow!("size must be non-zero (got `{s}`)"));
    }
    Ok((cols, rows))
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::terminate_pane;
    use super::{parse_duration, parse_timeout, worker_error};
    #[cfg(unix)]
    use crate::pane::{OutputHub, Pane};
    #[cfg(unix)]
    use crate::session::is_pid_alive;
    #[cfg(unix)]
    use std::sync::Arc;

    #[test]
    fn worker_error_reads_an_anyhow_chain_as_one_line() {
        let stderr = b"Error: claiming session `t2`\n\nCaused by:\n    No space left on device (os error 28)\n";
        assert_eq!(
            worker_error(&stderr[..]).as_deref(),
            Some("claiming session `t2`: No space left on device (os error 28)")
        );
        assert_eq!(worker_error(&b" \n"[..]), None);
    }
    use std::time::Duration;

    /// Only a failure to start the command itself gets the shell's 126/127:
    /// babysit's own setup failing (here, the log's directory is missing,
    /// a `NotFound` too) is 1.
    #[test]
    fn only_start_failures_get_shell_codes() {
        use super::spawn_failure_code;
        let missing = std::env::temp_dir()
            .join(format!("babysit-missing-{}", std::process::id()))
            .join("output.log");
        for tty in [false, true] {
            let setup = Pane::spawn(
                &["true".into()],
                24,
                80,
                &[],
                Some(&missing),
                OutputHub::new(),
                tty,
            )
            .err()
            .expect("the log cannot be opened");
            assert_eq!(spawn_failure_code(&setup), 1, "{setup:#}");
            let not_found = Pane::spawn(
                &["/nonexistent/babysit-test-program".into()],
                24,
                80,
                &[],
                None,
                OutputHub::new(),
                tty,
            )
            .err()
            .expect("the program does not exist");
            assert_eq!(spawn_failure_code(&not_found), 127, "{not_found:#}");
        }
    }

    /// Children started with `child_command` see neither the worker's
    /// private variable nor (on Linux, where the child marks them itself) a
    /// descriptor inherited without close-on-exec.
    #[test]
    fn child_commands_drop_the_worker_env_and_stray_descriptors() {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            // A descriptor without close-on-exec, as a careless caller passes.
            let (read, write) = nix::unistd::pipe().unwrap();
            let output = super::child_command("sh")
                .arg("-c")
                .arg(format!(
                    "[ -e /dev/fd/{} ] && echo leaked || echo closed",
                    write.as_raw_fd()
                ))
                .output()
                .unwrap();
            drop((read, write));
            let text = String::from_utf8_lossy(&output.stdout);
            assert_eq!(text.trim(), "closed");
        }
        // Setting the variable in this test process would race other tests,
        // so check that the command removes it from what it inherits.
        let removed = super::child_command("sh")
            .get_envs()
            .any(|(name, value)| name == super::WORKER_ENV_VAR && value.is_none());
        assert!(removed, "the variable is removed from the environment");
    }

    /// `/dev/fd` lists the open descriptors above stderr, and the worker's
    /// fallback marks each of them close-on-exec.
    #[test]
    fn open_descriptors_are_listed_and_marked_close_on_exec() {
        use nix::libc;
        use std::os::fd::AsRawFd;
        // Without close-on-exec, as a careless caller hands them down.
        let (read, write) = nix::unistd::pipe().unwrap();
        let fds = [read.as_raw_fd(), write.as_raw_fd()];
        let listed = super::open_fds_above_stderr().expect("/dev/fd is readable");
        assert!(fds.iter().all(|fd| listed.contains(fd)), "{listed:?}");
        assert!(listed.iter().all(|&fd| fd > 2), "{listed:?}");
        super::cloexec_open_fds();
        for fd in fds {
            // SAFETY: F_GETFD only reads the flags of a descriptor we own.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0, "fd {fd}");
        }
    }

    #[test]
    fn timeout_sentinels_mean_infinite() {
        // `0`, zero durations and the word forms => no deadline.
        assert_eq!(parse_timeout("0").unwrap(), None);
        assert_eq!(parse_timeout("0s").unwrap(), None);
        assert_eq!(parse_timeout("none").unwrap(), None);
        assert_eq!(parse_timeout("OFF").unwrap(), None);
        assert_eq!(parse_timeout("never").unwrap(), None);
        assert_eq!(parse_timeout("").unwrap(), None);
        // A real duration parses through.
        assert_eq!(parse_timeout("30s").unwrap(), Some(Duration::from_secs(30)));
        assert!(parse_timeout("abc").is_err());
    }

    #[test]
    fn parses_units_and_bare_seconds() {
        assert_eq!(parse_duration("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_duration("10m").unwrap(), Duration::from_secs(600));
        assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_duration("1d").unwrap(), Duration::from_secs(86400));
        assert_eq!(parse_duration("45").unwrap(), Duration::from_secs(45));
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_duration("").is_err());
        assert!(parse_duration("abc").is_err());
        assert!(parse_duration("10x").is_err());
    }

    #[test]
    fn parses_milliseconds() {
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_duration("0ms").unwrap(), Duration::from_millis(0));
        // `ms` must win over the `s`-suffix branch.
        assert_ne!(parse_duration("500ms").unwrap(), Duration::from_secs(500));
        assert!(parse_duration("ms").is_err());
    }

    #[test]
    fn rejects_overflowing_and_absurd_durations() {
        // `n * 86400` wraps in release builds (and panics in debug builds).
        assert!(parse_duration("300000000000000000d").is_err());
        assert!(parse_duration("213503982334602d").is_err());
        // Fits in a Duration, but `Instant::now() + d` or `Utc::now() - d`
        // would overflow.
        assert!(parse_duration("300000d").is_err());
        assert!(parse_duration("18446744073709551615ms").is_err());
        assert!(parse_timeout("300000d").is_err());
        assert!(crate::session::parse_age("300000000d").is_err());
        assert_eq!(
            parse_duration("36500d").unwrap(),
            Duration::from_secs(36500 * 86400)
        );
    }

    #[test]
    fn intervals_must_be_positive() {
        use super::parse_interval;
        assert!(parse_interval("0").is_err());
        assert!(parse_interval("0ms").is_err());
        assert_eq!(parse_interval("500ms").unwrap(), Duration::from_millis(500));
    }

    #[test]
    fn parses_size() {
        use super::parse_size;
        assert_eq!(parse_size("120x40").unwrap(), (120, 40));
        assert_eq!(parse_size("80X24").unwrap(), (80, 24));
        assert!(parse_size("120").is_err());
        assert!(parse_size("0x10").is_err());
        assert!(parse_size("axb").is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn termination_cleans_group_after_leader_already_exited() {
        let pid_file = std::env::temp_dir().join(format!(
            "babysit-kill-orphan-group-{}-{}.pid",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
        ));
        let script = format!(
            "(trap '' HUP; while :; do sleep 1; done) & echo $! > {}; exit 0",
            pid_file.display(),
        );
        let pane = Arc::new(
            Pane::spawn(
                &["sh".into(), "-c".into(), script],
                24,
                80,
                &[],
                None,
                OutputHub::new(),
                false,
            )
            .unwrap(),
        );
        let child_pid = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(raw) = std::fs::read_to_string(&pid_file)
                    && let Ok(pid) = raw.trim().parse::<u32>()
                    && pane.exit_info().is_some()
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("leader did not exit or child pid was not written");

        let termination = terminate_pane(&pane).await.unwrap();
        assert!(termination.signal_sent);
        assert!(termination.escalated);
        tokio::time::timeout(Duration::from_secs(2), async {
            while is_pid_alive(child_pid) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("orphaned process-group member survived cleanup");
        let _ = std::fs::remove_file(pid_file);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn termination_escalates_and_kills_the_process_group() {
        let pid_file = std::env::temp_dir().join(format!(
            "babysit-kill-group-{}-{}.pid",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
        ));
        let script = format!(
            "trap '' HUP; (trap '' HUP; while :; do sleep 1; done) & echo $! > {}; while :; do sleep 1; done",
            pid_file.display(),
        );
        let pane = Arc::new(
            Pane::spawn(
                &["sh".into(), "-c".into(), script],
                24,
                80,
                &[],
                None,
                OutputHub::new(),
                false,
            )
            .unwrap(),
        );
        let parent_pid = pane.pid.unwrap();

        let child_pid = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(raw) = std::fs::read_to_string(&pid_file)
                    && let Ok(pid) = raw.trim().parse::<u32>()
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("child pid was not written");

        let termination = terminate_pane(&pane).await.unwrap();
        assert!(
            termination.info.signaled,
            "ignored SIGHUP should require SIGKILL"
        );
        assert!(termination.escalated);

        tokio::time::timeout(Duration::from_secs(2), async {
            while is_pid_alive(parent_pid) || is_pid_alive(child_pid) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("parent or descendant survived confirmed termination");
        let _ = std::fs::remove_file(pid_file);
    }
}
