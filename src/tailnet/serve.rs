//! `babysit serve` (the resident gateway), the in-process exec client that
//! `--host ts://<name>` uses (and the legacy `__tailnet-exec` helper around
//! it), and the `babysit tailnet status|login` clients of its local socket.
//!
//! serve is only a gateway: sessions stay owned by their own workers, so
//! restarting it never touches them.

use super::exec::{self, Keepalive, TRANSPORT_FAILURE};
use super::frame::{self, ExecHeader, PROTOCOL_VERSION};
use super::health::{
    self, CONTROL_GRACE, ConnectTimeouts, ControlLookups, ControlVerdict, Degraded, Startup,
};
use super::{AbortOnDrop, ExecReply, Host, Identity, LocalRequest, PORT, Status};
use crate::paths::Babysit;
use crate::remote::RemoteOutput;
use anyhow::{Context, Result, bail};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tailscale::{AuthState, Device, NodeInfo};
use tokio::net::{UnixListener, UnixStream};

pub(super) fn log(message: impl std::fmt::Display) {
    eprintln!(
        "{} babysit serve: {message}",
        chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%z")
    );
}

/// `~/.babysit/tailnet`: the node's key state (private).
pub fn state_dir(bs: &Babysit) -> PathBuf {
    bs.root().join("tailnet")
}

/// Create (or verify) the private key state directory, together with the
/// state root when this is the first babysit use on the host.
fn prepare_state_dir(bs: &Babysit) -> Result<PathBuf> {
    let dir = state_dir(bs);
    crate::control::ensure_private_dir(&dir).context("preparing the tailnet key directory")?;
    Ok(dir)
}

fn identity(node: &NodeInfo) -> Identity {
    Identity {
        user: node.user,
        tagged: !node.tags.is_empty(),
    }
}

struct Shared {
    /// The current tailnet node, `None` while (re)starting it.
    device: std::sync::RwLock<Option<Arc<Device>>>,
    status: Mutex<Status>,
    exe: PathBuf,
    /// When this process started: every node restart re-executes serve, so
    /// this is also when the current node started.
    started: Instant,
    /// Set when the node must be rebuilt although it still answers the
    /// health probe (a panic, or connections to peers that keep timing out).
    degraded: Arc<Degraded>,
    connect_timeouts: ConnectTimeouts,
    /// This node as control last reported it (see [`self_node`]).
    self_node: Mutex<Option<NodeInfo>>,
    /// Whether control answers this node's own lookup (see `health_check`).
    control: Mutex<ControlLookups>,
    /// This machine's sessions, for `babysit events`.
    feed: crate::feed::Feed,
    /// Turns for bulk connections (see [`BULK_CONNECTIONS`]).
    bulk: tokio::sync::Semaphore,
}

impl Shared {
    fn device(&self) -> Option<Arc<Device>> {
        self.device.read().unwrap().clone()
    }

    fn set_device(&self, device: Arc<Device>) {
        *self.device.write().unwrap() = Some(device);
    }

    fn take_device(&self) -> Option<Arc<Device>> {
        self.device.write().unwrap().take()
    }
}

/// Bulk connections (large `cat --host` transfers) of this machine at once,
/// whatever the number of processes that want one; the others wait, in order,
/// before they dial. The tailnet stack has no congestion control and sends
/// all connections through one queue, so every open bulk connection keeps up
/// to a TCP window (64 KiB) queued ahead of everyone else's packets: with
/// dozens of them on a slow path, small requests took longer than their
/// timeouts. Eight fill about 9 MB/s at a round trip of 44 ms.
const BULK_CONNECTIONS: usize = 8;
/// How often a waiting bulk client is told that it still waits. Well below
/// [`EXEC_REPLY_TIMEOUT`], within which the client expects each reply.
const QUEUED_INTERVAL: Duration = Duration::from_secs(10);
/// How often a listening node is probed (see `health_check`).
const HEALTH_INTERVAL: Duration = Duration::from_secs(15);
/// How long one health lookup may take.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);
const RESTART_DELAY: Duration = Duration::from_secs(3);
/// A degraded node is restarted no sooner than this after serve started, so
/// a runtime that panicked on every start could not restart serve in a
/// tight loop.
const MIN_UPTIME_BEFORE_REBUILD: Duration = Duration::from_secs(30);
/// Connection timeouts rebuild the node at most once per this window.
const CONNECT_TIMEOUT_REBUILD_WINDOW: Duration = Duration::from_secs(120);
/// How long a dial may take to connect to the peer. Longer than the
/// tailnet runtime's new-handshake timeout (15 s, patch 0004) plus a round
/// trip: after a peer restarts, the first packets go to its old session and
/// are dropped until that timeout starts a new handshake, so a 15-second
/// bound failed nearly every first dial to a restarted peer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(25);
/// How long an accepted connection may wait for the peer lookup that
/// authorizes it.
const PEER_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
/// A started node that is not on the tailnet after this long (not counting
/// time spent waiting for a login) is restarted; see `health::watch_startup`.
const STARTUP_DEADLINE: Duration = Duration::from_secs(120);
const STARTUP_CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// `BABYSIT_SERVE_TRACE=<filter>` (an `EnvFilter`, e.g.
/// `ts_runtime=debug,warn`) writes the tailnet runtime's tracing to stderr,
/// which the service sends to serve.log. Off by default.
fn init_tracing() {
    let Some(filter) = std::env::var("BABYSIT_SERVE_TRACE")
        .ok()
        .filter(|filter| !filter.is_empty())
    else {
        return;
    };
    match tracing_subscriber::EnvFilter::try_new(&filter) {
        Ok(filter) => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(std::io::stderr)
                .with_ansi(false)
                .try_init();
        }
        Err(error) => log(format!("ignoring BABYSIT_SERVE_TRACE: {error}")),
    }
}

/// Run the gateway in the foreground until SIGINT/SIGTERM.
pub async fn run(bs: &Babysit, hostname: Option<String>) -> Result<()> {
    let node = match hostname {
        Some(name) => super::node_name(&name),
        None => super::default_node_name()?,
    };
    let socket = bs.serve_socket_path();
    let dir = prepare_state_dir(bs)?;
    let lock = InstanceLock::acquire(&dir.join(LOCK_FILE))?;
    // A serve from before the lock (0.49 and older) holds none.
    if UnixStream::connect(&socket).await.is_ok() {
        bail!(
            "babysit serve is already running (socket {})",
            socket.display()
        );
    }

    raise_open_file_limit();
    reap_inherited_children();
    let key_file = dir.join("keys.json");
    let key_state = tailscale::config::load_key_file(&key_file, Default::default())
        .await
        .with_context(|| format!("loading tailnet keys from {}", key_file.display()))?;
    std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("securing {}", key_file.display()))?;
    init_tracing();
    let mut config = tailscale::Config::from(key_state);
    config.requested_hostname = Some(node.clone());
    config.client_name = Some(format!("babysit/{}", env!("CARGO_PKG_VERSION")));
    // Another control server (e.g. Headscale), as tailscale-rs names it.
    if let Some(url) = std::env::var("TS_CONTROL_URL")
        .ok()
        .filter(|url| !url.is_empty())
    {
        config.control_server_url = url
            .parse()
            .with_context(|| format!("invalid TS_CONTROL_URL {url:?}"))?;
    }
    let auth_key = std::env::var("TS_AUTHKEY")
        .ok()
        .filter(|key| !key.is_empty());

    // Both aws-lc-rs and ring are compiled in (see Cargo.toml), so rustls
    // needs an explicit process-wide choice before control connects.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let started = Instant::now();
    let degraded = Arc::new(Degraded::new());
    health::install_panic_hook(degraded.clone());
    let shared = Arc::new(Shared {
        device: std::sync::RwLock::new(None),
        status: Mutex::new(Status {
            node: node.clone(),
            version: env!("CARGO_PKG_VERSION").into(),
            auth: "connecting".into(),
            login_url: None,
            ipv4: None,
            listening: false,
        }),
        exe: super::stable_exe(),
        started,
        degraded,
        connect_timeouts: ConnectTimeouts::new(started, CONNECT_TIMEOUT_REBUILD_WINDOW),
        self_node: Mutex::new(None),
        control: Mutex::new(ControlLookups::default()),
        feed: crate::feed::Feed::new(),
        bulk: tokio::sync::Semaphore::new(BULK_CONNECTIONS),
    });

    let listener = bind_local(&socket)?;
    let local = tokio::spawn(local_loop(listener, shared.clone()));
    let supervisor = tokio::spawn(supervise(
        shared.clone(),
        config,
        auth_key,
        socket.clone(),
        lock.fd(),
    ));

    // Sessions that started and finished while the disk was full wait in
    // the memory-backed spill directory: move them once the disk has room.
    let unspill = tokio::spawn({
        let bs = bs.clone();
        async move {
            loop {
                crate::spill::move_finished(&bs).await;
                tokio::time::sleep(crate::spill::MOVE_INTERVAL * 6).await;
            }
        }
    });

    // Index the sessions a version without the index started, then keep the
    // index of unfinished ones tidy.
    let tidy = tokio::spawn({
        let bs = bs.clone();
        async move {
            let first = bs.clone();
            let _ = tokio::task::spawn_blocking(move || crate::index::rebuild(&first)).await;
            loop {
                tokio::time::sleep(crate::index::TIDY_INTERVAL).await;
                let bs = bs.clone();
                let _ = tokio::task::spawn_blocking(move || crate::index::tidy(&bs)).await;
            }
        }
    });

    let feed = tokio::spawn({
        let (bs, shared) = (bs.clone(), shared.clone());
        async move { shared.feed.run(&bs, log).await }
    });

    #[cfg(target_os = "linux")]
    guard_memory(bs.clone());

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
    feed.abort();
    unspill.abort();
    tidy.abort();
    supervisor.abort();
    local.abort();
    let _ = std::fs::remove_file(&socket);
    log("stopped");
    drop(lock);
    Ok(())
}

/// Watch the memory of all sessions for as long as this process lives, on a
/// thread of its own: a busy runtime must not hold it up.
#[cfg(target_os = "linux")]
fn guard_memory(bs: Babysit) {
    std::thread::spawn(move || {
        let watched = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(anyhow::Error::from)
            .and_then(|runtime| runtime.block_on(crate::memguard::run(&bs, |line| log(line))));
        if let Err(error) = watched {
            log(format!("cannot watch the memory of sessions: {error:#}"));
        }
    });
}

/// serve's lock file in its state directory (see [`InstanceLock`]).
const LOCK_FILE: &str = "serve.lock";

/// The environment variable that hands the lock's descriptor to the new
/// image of a restarting serve (see [`restart_process`]).
const LOCK_FD_VAR: &str = "BABYSIT_SERVE_LOCK_FD";

/// The single-instance lock: an exclusive `flock` on [`LOCK_FILE`], held for
/// serve's whole life, through its restarts. Two serves with the same node
/// keys would fight over the node, and the second would remove the first
/// one's socket.
struct InstanceLock(nix::fcntl::Flock<std::fs::File>);

impl InstanceLock {
    fn acquire(path: &Path) -> Result<Self> {
        let inherited = std::env::var(LOCK_FD_VAR)
            .ok()
            .and_then(|fd| fd.parse().ok());
        Self::acquire_with(path, inherited)
    }

    /// [`Self::acquire`], taking over the descriptor `inherited` when it is
    /// open on `path` (see [`inherited_lock`]).
    fn acquire_with(path: &Path, inherited: Option<std::os::fd::RawFd>) -> Result<Self> {
        use nix::fcntl::{Flock, FlockArg};
        use std::os::unix::fs::OpenOptionsExt;
        let file = match inherited.and_then(|fd| inherited_lock(path, fd)) {
            Some(file) => file,
            None => std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path)
                .with_context(|| format!("opening {}", path.display()))?,
        };
        match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            Ok(lock) => Ok(Self(lock)),
            Err((_, nix::errno::Errno::EWOULDBLOCK)) => bail!(
                "babysit serve is already running (it holds {})",
                path.display()
            ),
            Err((_, errno)) => Err(errno).with_context(|| format!("locking {}", path.display())),
        }
    }

    fn fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.0.as_raw_fd()
    }
}

/// The lock a restarting serve handed to this image (see
/// [`restart_process`]): descriptor `fd` (from [`LOCK_FD_VAR`]), if it is
/// open on `path`. Locking it again keeps the lock the old image held, with
/// no moment in which another serve could take it.
fn inherited_lock(path: &Path, fd: std::os::fd::RawFd) -> Option<std::fs::File> {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::MetadataExt;
    if fd <= 2 {
        return None;
    }
    // Open at all? (A stale variable may name nothing, or anything.)
    fcntl(fd, FcntlArg::F_GETFD).ok()?;
    // The commands serve runs must not inherit it, even when it is not
    // taken over below (say the lock file was removed while the previous
    // image ran): `restart_process` cleared the flag for the exec. Only
    // `restart_process` sets the variable, so the descriptor is the old
    // lock's; it is not closed, as an unknown descriptor must never be.
    fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).ok()?;
    // SAFETY: `fd` is open, and nothing else in this process uses it: it
    // was handed over by the previous image, which this one replaced. The
    // probe does not close it unless it is taken over below.
    let probe = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
    let (open, named) = (probe.metadata().ok()?, std::fs::metadata(path).ok()?);
    if (open.dev(), open.ino()) != (named.dev(), named.ino()) {
        return None;
    }
    Some(std::mem::ManuallyDrop::into_inner(probe))
}

/// Start the node and serve until it dies, then start serve again as a fresh
/// process. The key state is on disk, so a logged-in node stays logged in.
///
/// A dead node is never replaced inside the same process: tailscale-rs does
/// not stop everything a node started (DERP clients, actors), and what is
/// left behind keeps reconnecting and panicking at full CPU. Re-executing
/// serve is the only restart that leaves none of it behind.
///
/// A node reported degraded (see `health`) is stopped the same way, even
/// though it may still answer the health probe.
async fn supervise(
    shared: Arc<Shared>,
    config: tailscale::Config,
    auth_key: Option<String>,
    socket: PathBuf,
    lock_fd: std::os::fd::RawFd,
) {
    let node = shared.status.lock().unwrap().node.clone();
    if let Some(warning) = super::service::outdated_unit_warning() {
        log(format!("warning: {warning}"));
    }
    log(format!("starting node {node}"));
    let watchdog = AbortOnDrop(tokio::spawn({
        let shared = shared.clone();
        async move {
            let status = || {
                let status = shared.status.lock().unwrap();
                (
                    Startup::of(status.listening, &status.auth),
                    status.auth.clone(),
                )
            };
            health::watch_startup(
                status,
                &shared.degraded,
                STARTUP_DEADLINE,
                STARTUP_CHECK_INTERVAL,
            )
            .await;
        }
    }));
    let error = health::run_until_degraded(
        run_node(&shared, &config, auth_key),
        &shared.degraded,
        shared.started,
        MIN_UPTIME_BEFORE_REBUILD,
    )
    .await;
    drop(watchdog);
    // Keep the node until exec replaces this process. Dropping the last
    // reference stops its runtime in-process, and that teardown races with
    // the node's own tasks (tailscale-rs has panicked in it); exec discards
    // the node anyway.
    let _device = shared.take_device();
    match shared.degraded.panics() {
        0 => log(format!("node stopped: {error:#}")),
        panics => log(format!("node stopped: {error:#} ({panics} panics)")),
    }
    // Remote commands still running are children of this process; the new
    // image would not know them. Their connections went with the node, so
    // end them as a disconnect would (SIGHUP, then SIGKILL), and leave a
    // moment for their exec tasks to reap them.
    exec::RUNNING.signal_all(nix::sys::signal::Signal::SIGHUP);
    tokio::time::sleep(RESTART_DELAY).await;
    exec::RUNNING.signal_all(nix::sys::signal::Signal::SIGKILL);
    tokio::time::sleep(Duration::from_millis(200)).await;
    restart_process(&socket, lock_fd);
}

/// Start the node and serve on it until it dies. Returns why it stopped.
async fn run_node(
    shared: &Arc<Shared>,
    config: &tailscale::Config,
    auth_key: Option<String>,
) -> anyhow::Error {
    let device = match Device::new(config, auth_key).await {
        Ok(device) => Arc::new(device),
        Err(error) => return anyhow::Error::new(error).context("starting the tailnet node"),
    };
    shared.set_device(device.clone());
    let auth = AbortOnDrop(tokio::spawn(track_auth(shared.clone(), device.clone())));
    let error = serve_node(shared, &device).await;
    drop(auth);
    error
}

/// Replaces this process with a fresh `babysit serve` (same executable,
/// arguments and environment; same pid, so a service manager sees no exit).
/// The local socket file is removed first: the new process must not mistake
/// it for another running serve. The single-instance lock (`lock_fd`) stays
/// open across the exec and the new image takes it over (see
/// [`inherited_lock`]), so no other serve can start in between. Exits if the
/// exec fails, so a service manager can restart serve instead.
fn restart_process(socket: &Path, lock_fd: std::os::fd::RawFd) -> ! {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    use std::os::unix::process::CommandExt;
    let _ = std::fs::remove_file(socket);
    // The path serve was started as (e.g. /opt/homebrew/bin/babysit), so an
    // upgraded binary is picked up; current_exe may name a removed file.
    let exe = super::stable_exe();
    log(format!("restarting serve ({})", exe.display()));
    let mut command = std::process::Command::new(&exe);
    command.args(std::env::args_os().skip(1));
    if fcntl(lock_fd, FcntlArg::F_SETFD(FdFlag::empty())).is_ok() {
        command.env(LOCK_FD_VAR, lock_fd.to_string());
    }
    let error = command.exec();
    log(format!("restarting serve failed: {error}; exiting"));
    std::process::exit(1);
}

/// Reap the children a previous image of this process left exited (see
/// `supervise`): a restart keeps the pid, so a command that died just before
/// the exec is a child of this image and would stay a zombie. Runs before
/// this image starts any child of its own.
fn reap_inherited_children() {
    use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
    while let Ok(status) = waitpid(nix::unistd::Pid::from_raw(-1), Some(WaitPidFlag::WNOHANG)) {
        if status == WaitStatus::StillAlive {
            break;
        }
    }
}

fn bind_local(socket: &Path) -> Result<UnixListener> {
    if let Some(parent) = socket.parent() {
        crate::control::ensure_private_dir(parent)?;
    }
    let _ = std::fs::remove_file(socket);
    let listener =
        UnixListener::bind(socket).with_context(|| format!("binding {}", socket.display()))?;
    crate::control::secure_socket(socket)?;
    Ok(listener)
}

/// Keep `status.auth` current until the node is authorized, logging the
/// login URL once per URL.
async fn track_auth(shared: Arc<Shared>, device: Arc<Device>) {
    let mut announced: Option<String> = None;
    loop {
        let state = tokio::time::timeout(Duration::from_secs(10), device.is_authorized()).await;
        let (auth, url) = match state {
            Ok(Ok(AuthState::Authorized)) => ("authorized", None),
            Ok(Ok(AuthState::NotAuthorized(url))) => ("needs_login", Some(url.to_string())),
            Ok(Err(tailscale::Error::AuthKeyRejected)) => ("key_rejected", None),
            Ok(Err(_)) | Err(_) => ("connecting", None),
        };
        if let Some(url) = &url
            && announced.as_ref() != Some(url)
        {
            log(format!(
                "not logged in; open {url} (or run `babysit tailnet login`)"
            ));
            announced = Some(url.clone());
        }
        {
            let mut status = shared.status.lock().unwrap();
            if status.listening {
                return;
            }
            status.auth = auth.into();
            status.login_url = url;
        }
        if auth == "authorized" {
            return;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Wait for a tailnet address, then accept owner-only exec connections until
/// the node dies. Returns why it stopped.
async fn serve_node(shared: &Arc<Shared>, device: &Arc<Device>) -> anyhow::Error {
    let ipv4 = match device.ipv4_addr().await {
        Ok(ipv4) => ipv4,
        Err(error) => return anyhow::Error::new(error).context("waiting for a tailnet address"),
    };
    let listener = match device.tcp_listen((ipv4, PORT).into()).await {
        Ok(listener) => listener,
        Err(error) => return anyhow::Error::new(error).context("listening on the tailnet"),
    };
    {
        let mut status = shared.status.lock().unwrap();
        status.ipv4 = Some(ipv4.to_string());
        status.listening = true;
        status.auth = "authorized".into();
        status.login_url = None;
    }
    log(format!("listening on {ipv4}:{PORT}"));
    let health = async {
        let mut health = tokio::time::interval(HEALTH_INTERVAL);
        loop {
            health.tick().await;
            if let Err(error) = health_check(shared, device).await {
                return error.context("tailnet runtime stopped");
            }
        }
    };
    accept_while_healthy(
        || listener.accept(),
        health,
        |stream| handle_peer(shared, device, stream),
    )
    .await
}

/// Accept connections and hand each to `handle` until `health` ends, then
/// return its error. `health` runs alongside the accepts, not in turns with
/// them: a health check waits up to [`LOOKUP_TIMEOUT`] for control (twice,
/// see `health_check`), and a peer's exec client gives up on a connection
/// that is not answered within its keepalive timeout. An accept is dropped
/// only when `health` ends.
async fn accept_while_healthy<T, E, A, Fut>(
    mut accept: A,
    health: impl std::future::Future<Output = anyhow::Error>,
    mut handle: impl FnMut(T),
) -> anyhow::Error
where
    E: std::fmt::Display,
    A: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::result::Result<T, E>>,
{
    tokio::pin!(health);
    loop {
        tokio::select! {
            biased;
            error = &mut health => return error,
            accepted = accept() => match accepted {
                Ok(connection) => handle(connection),
                Err(error) => {
                    log(format!("accept failed: {error}"));
                    tokio::select! {
                        error = &mut health => return error,
                        _ = tokio::time::sleep(ACCEPT_RETRY_DELAY) => {}
                    }
                }
            },
        }
    }
}

/// Authorize an accepted tailnet connection and serve its exec request, in
/// a task of its own.
fn handle_peer(shared: &Arc<Shared>, device: &Arc<Device>, stream: tailscale::netstack::TcpStream) {
    let shared = shared.clone();
    let device = device.clone();
    tokio::spawn(async move {
        let remote = stream.remote_addr();
        let verdict = tokio::time::timeout(
            PEER_CHECK_TIMEOUT,
            check_peer(&shared, &device, remote.ip()),
        )
        .await
        .unwrap_or_else(|_| Err("timed out looking up the peer".into()));
        let peer_name = verdict
            .as_ref()
            .map(|(name, _)| name.clone())
            .unwrap_or_default();
        match verdict.and_then(|(_, result)| result) {
            Ok(()) => {
                // A peer reached this node: it carries traffic, so
                // timeouts so far are not its fault.
                shared.connect_timeouts.connected();
                if let Err(error) = exec::serve(stream, &shared.exe, Keepalive::default()).await {
                    log(format!("exec from {peer_name} ({remote}): {error:#}"));
                }
            }
            Err(reason) => {
                log(format!("refused {peer_name} ({remote}): {reason}"));
                exec::refuse(stream, &format!("refused by babysit serve: {reason}")).await;
            }
        }
    });
}

/// Whether the runtime itself still works: the peer tracker answers from
/// the netmap it holds, without control. tailscale-rs does not restart an
/// actor that panics, so a failed or hung answer means the node must be
/// rebuilt. A panic in an actor this does not reach is caught by the panic
/// hook instead (see `health`).
async fn runtime_answers(device: &Device) -> Result<()> {
    tokio::time::timeout(LOOKUP_TIMEOUT, device.peers())
        .await
        .context("peer list hung")??;
    Ok(())
}

/// The periodic health check of a listening node: the runtime must answer
/// ([`runtime_answers`]), and control must have sent this node a map
/// response recently ([`control_heard`]).
///
/// The self node lookup does not tell: the runtime answers it from a cache
/// that outlives a dead control connection. When control drops the
/// connection (it does so for every node at once now and then), or its path
/// dies silently, the runtime's control actor starts again and reconnects,
/// while the runtime and its connections to peers keep working. That is no
/// reason to rebuild the node, which could not get back on the tailnet
/// before control answers anyway; only silence for [`CONTROL_GRACE`] is.
async fn health_check(shared: &Shared, device: &Device) -> Result<()> {
    runtime_answers(device).await?;
    let last = match tokio::time::timeout(LOOKUP_TIMEOUT, device.last_map_response()).await {
        Ok(Ok(last)) => last,
        Ok(Err(_)) | Err(_) => None,
    };
    let answered = health::control_heard(last, Instant::now());
    if answered && let Ok(Ok(node)) = tokio::time::timeout(LOOKUP_TIMEOUT, device.self_node()).await
    {
        *shared.self_node.lock().unwrap() = Some(node);
    }
    let verdict = shared
        .control
        .lock()
        .unwrap()
        .record(answered, Instant::now(), CONTROL_GRACE);
    match verdict {
        ControlVerdict::Fine => {}
        ControlVerdict::Unanswered => log(format!(
            "control has sent this node nothing for over {}s; keeping the node (connections to known peers keep working) for up to {}s while it reconnects",
            health::CONTROL_SILENCE.as_secs(),
            CONTROL_GRACE.as_secs()
        )),
        ControlVerdict::Recovered { for_ } => {
            log(format!("control answers again after {}s", for_.as_secs()));
        }
        ControlVerdict::Rebuild { for_ } => {
            bail!(
                "control has sent this node nothing for another {}s",
                for_.as_secs()
            )
        }
    }
    Ok(())
}

/// This node as control reports it. Once known it is kept (the health check
/// refreshes it), so authorizing and dialing peers keep working while
/// control does not answer; see `health_check`.
async fn self_node(shared: &Shared, device: &Device, limit: Duration) -> Result<NodeInfo> {
    if let Some(node) = shared.self_node.lock().unwrap().clone() {
        return Ok(node);
    }
    let node = tokio::time::timeout(limit, device.self_node())
        .await
        .context("self node lookup hung")??;
    *shared.self_node.lock().unwrap() = Some(node.clone());
    Ok(node)
}

/// Babysit peers this node would accept connections from, sorted by name.
async fn list_hosts(shared: &Shared, device: &Device) -> Result<Vec<Host>> {
    let this = self_node(shared, device, LOOKUP_TIMEOUT).await?;
    let peers = tokio::time::timeout(LOOKUP_TIMEOUT, device.peers())
        .await
        .context("peer list hung")??;
    let this = identity(&this);
    let mut hosts: Vec<Host> = peers
        .iter()
        .filter(|peer| super::authorize(&this, Some(&identity(peer))).is_ok())
        .filter_map(|peer| {
            let name = super::host_from_node(&peer.hostname)?;
            Some(Host {
                name: name.to_string(),
                node: peer.hostname.clone(),
                ipv4: peer.tailnet_address.ipv4.addr().to_string(),
                online: online(peer),
            })
        })
        .collect();
    hosts.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(hosts)
}

/// Whether control reports the node online (`None`: unknown).
fn online(node: &NodeInfo) -> Option<bool> {
    // `NodeStatus` is not re-exported; its Display is stable
    // ("online", "offline, …", "unknown").
    match node.status.to_string() {
        status if status == "online" => Some(true),
        status if status.starts_with("offline") => Some(false),
        _ => None,
    }
}

/// How long a client waits for serve's answer to `hosts`: serve looks up this
/// node and the peer list, each within [`LOOKUP_TIMEOUT`].
const HOSTS_REPLY_TIMEOUT: Duration = Duration::from_secs(25);
/// How long a client waits for serve's answer to `status`, which serve has
/// at hand.
const STATUS_REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a client waits for serve's answer to `exec`: a dial answers
/// within 28 seconds (see [`PEER_LOOKUP_TIMEOUT`]).
const EXEC_REPLY_TIMEOUT: Duration = Duration::from_secs(30);

/// Send `request` to the local serve and read its one-line answer, within
/// `limit` (a wedged serve, the case self-healing is for, never answers).
async fn local_request(
    bs: &Babysit,
    request: &LocalRequest,
    limit: Duration,
) -> Result<(UnixStream, String)> {
    let mut stream = connect_local(bs).await?;
    frame::write_line(&mut stream, request).await?;
    let line = read_reply(&mut stream, limit).await?;
    Ok((stream, line))
}

/// The next reply line of the local serve, within `limit`.
async fn read_reply(stream: &mut UnixStream, limit: Duration) -> Result<String> {
    tokio::time::timeout(limit, frame::read_line(stream))
        .await
        .map_err(|_| anyhow::anyhow!("babysit serve did not answer within {}s", limit.as_secs()))??
        .context("babysit serve closed the connection")
}

/// Ask the local serve for the babysit hosts on the tailnet.
pub async fn hosts(bs: &Babysit) -> Result<Vec<Host>> {
    let (_, line) = local_request(bs, &LocalRequest::Hosts, HOSTS_REPLY_TIMEOUT).await?;
    serde_json::from_str::<std::result::Result<Vec<Host>, String>>(&line)?
        .map_err(|error| anyhow::anyhow!(error))
}

/// Runs `contact` unless control reports `host` offline: a connection to an
/// offline node is never answered and would only wait out the connect
/// timeout, holding up every command that waits for all hosts.
async fn unless_offline<T>(
    host: &Host,
    contact: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    if host.online == Some(false) {
        anyhow::bail!("offline");
    }
    contact.await
}

/// One row of `babysit hosts`.
struct HostRow {
    /// `ts://<name>`, or `local` for this machine when its node does not listen.
    host: String,
    /// The `<name>` of `ts://<name>` (`None`: this machine, not listening).
    name: Option<String>,
    node: String,
    ipv4: Option<String>,
    online: Option<bool>,
    is_self: bool,
    probe: Result<crate::remote::RemoteInfo>,
    /// `--usage`: the snapshot, or why there is none.
    usage: Option<Result<super::usage::HostUsage>>,
}

impl HostRow {
    /// The STATUS column; why a host is unreachable goes on its own line.
    fn status(&self) -> String {
        match &self.probe {
            Ok(info) => format!("ok (babysit {})", info.version),
            Err(_) if self.online == Some(false) => "offline".into(),
            Err(_) => "unreachable".into(),
        }
    }

    /// The host's label (`babysit host-label`): `None` without one, when it
    /// could not be probed, or from a babysit older than 0.40.0.
    fn label(&self) -> Option<&str> {
        self.probe.as_ref().ok()?.label.as_deref()
    }

    /// The host's description (`babysit host-description`): `None` without
    /// one, when it could not be probed, or from a babysit older than 0.41.0.
    fn description(&self) -> Option<&str> {
        self.probe.as_ref().ok()?.description.as_deref()
    }

    fn json(&self) -> serde_json::Value {
        let mut row = serde_json::json!({
            "name": self.name,
            "host": self.host,
            "label": self.label(),
            "node": self.node,
            "ipv4": self.ipv4,
            "online": self.online,
            "self": self.is_self,
            "reachable": self.probe.is_ok(),
            "version": self.probe.as_ref().ok().map(|info| info.version.clone()),
            "description": self.description(),
            "error": self.probe.as_ref().err().map(|e| format!("{e:#}")),
        });
        if let Some(usage) = &self.usage {
            row["usage"] = match usage {
                Ok(usage) => serde_json::to_value(usage).unwrap_or_default(),
                Err(_) => serde_json::Value::Null,
            };
            row["usage_error"] = match usage {
                Ok(_) => serde_json::Value::Null,
                Err(error) => format!("{error:#}").into(),
            };
        }
        row
    }
}

/// The snapshot of `target`'s usage (`__host-info`).
async fn remote_usage(bs: &Babysit, target: &str) -> Result<super::usage::HostUsage> {
    let output = crate::remote::capture(bs, target, &["__host-info".to_string()]).await?;
    if !output.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("__host-info") {
            bail!("babysit there is older than 0.41.0 and does not report usage");
        }
        bail!("__host-info failed: {}", one_line(&stderr));
    }
    serde_json::from_slice(&output.stdout).context("invalid __host-info output")
}

/// `babysit hosts`: list babysit hosts and probe each with `__remote-info`
/// (except those control reports offline); `usage` also asks each reachable
/// one for its usage snapshot, and `include_self` lists this machine first.
pub async fn hosts_command(
    bs: &Babysit,
    json: bool,
    usage: bool,
    include_self: bool,
) -> Result<()> {
    let hosts = hosts(bs).await?;
    // This machine is sampled while the other hosts are probed.
    let this = async {
        if !include_self {
            return Ok(None);
        }
        let status = status(bs).await?;
        let host = self_host(&status);
        let name = host
            .as_deref()
            .and_then(super::host_name)
            .map(str::to_string);
        let snapshot = if usage {
            let home = directories::BaseDirs::new()
                .map(|base| base.home_dir().to_path_buf())
                .context("could not determine home directory")?;
            Some(Ok(super::usage::collect(&home).await))
        } else {
            None
        };
        anyhow::Ok(Some(HostRow {
            host: host.unwrap_or_else(|| "local".into()),
            name,
            node: status.node,
            ipv4: status.ipv4,
            online: Some(status.listening),
            is_self: true,
            probe: Ok(crate::remote::RemoteInfo::local(bs)),
            usage: snapshot,
        }))
    };
    let probes = futures_join(hosts.iter().map(|host| {
        let host = host.clone();
        let bs = bs.clone();
        async move {
            let target = format!("{}{}", super::HOST_SCHEME, host.name);
            let probe = unless_offline(&host, crate::remote::verify(&bs, &target)).await;
            let snapshot = match (&probe, usage) {
                (_, false) => None,
                (Ok(_), true) => Some(remote_usage(&bs, &target).await),
                (Err(_), true) => Some(Err(anyhow::anyhow!("not reachable"))),
            };
            (probe, snapshot)
        }
    }));
    let (this, probes) = tokio::join!(this, probes);
    let rows: Vec<HostRow> = this?
        .into_iter()
        .chain(
            hosts
                .into_iter()
                .zip(probes)
                .map(|(host, (probe, snapshot))| HostRow {
                    host: format!("{}{}", super::HOST_SCHEME, host.name),
                    name: Some(host.name),
                    node: host.node,
                    ipv4: Some(host.ipv4),
                    online: host.online,
                    is_self: false,
                    probe,
                    usage: snapshot,
                }),
        )
        .collect();
    if json {
        let rows: Vec<serde_json::Value> = rows.iter().map(HostRow::json).collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    print!("{}", hosts_table(&rows));
    Ok(())
}

/// The text table of `babysit hosts`: one line per host, plus indented lines
/// for why it is unreachable and, with `--usage`, its usage.
fn hosts_table(rows: &[HostRow]) -> String {
    let host_cell = |row: &HostRow| {
        if row.is_self {
            format!("{} (this host)", row.host)
        } else {
            row.host.clone()
        }
    };
    let statuses: Vec<String> = rows.iter().map(HostRow::status).collect();
    let host_width = rows
        .iter()
        .map(|row| host_cell(row).len())
        .max()
        .unwrap_or(0)
        .max(4);
    let label_width = rows
        .iter()
        .map(|row| row.label().unwrap_or("-").chars().count())
        .max()
        .unwrap_or(0)
        .max(5);
    let status_width = statuses.iter().map(String::len).max().unwrap_or(0).max(6);
    let mut out = format!(
        "{:<host_width$}  {:<label_width$}  {:<15}  {:<status_width$}  DESCRIPTION\n",
        "HOST", "LABEL", "ADDRESS", "STATUS"
    );
    for (row, status) in rows.iter().zip(&statuses) {
        let line = format!(
            "{:<host_width$}  {:<label_width$}  {:<15}  {:<status_width$}  {}",
            host_cell(row),
            row.label().unwrap_or("-"),
            row.ipv4.as_deref().unwrap_or("-"),
            status,
            row.description().unwrap_or("-"),
        );
        out.push_str(line.trim_end());
        out.push('\n');
        if let Err(error) = &row.probe
            && row.online != Some(false)
        {
            out.push_str(&format!("    {}\n", one_line(&format!("{error:#}"))));
        }
        match &row.usage {
            Some(Ok(usage)) => out.push_str(&format!("    {}\n", super::usage::summary(usage))),
            Some(Err(error)) if row.probe.is_ok() => {
                out.push_str(&format!(
                    "    usage unavailable: {}\n",
                    one_line(&format!("{error:#}"))
                ));
            }
            _ => {}
        }
    }
    out
}

fn one_line(text: &str) -> String {
    text.lines().last().unwrap_or_default().trim().to_string()
}

/// Run futures concurrently and collect their outputs in order.
async fn futures_join<F>(futures: impl Iterator<Item = F>) -> Vec<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    let handles: Vec<_> = futures.map(tokio::spawn).collect();
    let mut out = Vec::with_capacity(handles.len());
    for handle in handles {
        out.push(handle.await.expect("probe task panicked"));
    }
    out
}

/// `babysit list --all-hosts`: `list` on this host and every babysit host
/// (those control reports offline are reported, not contacted).
/// `cmd_max` shortens the merged JSON rows' `cmd` here, so that it does not
/// depend on every host's babysit knowing `--cmd-max`.
pub async fn list_all_hosts(
    bs: &Babysit,
    args: Vec<String>,
    json: bool,
    cmd_max: Option<usize>,
) -> Result<()> {
    let hosts = hosts(bs).await?;
    let exe = super::stable_exe();
    // This host (`None`) first, then each babysit host.
    let peers: Vec<Option<Host>> = std::iter::once(None)
        .chain(hosts.into_iter().map(Some))
        .collect();
    let targets: Vec<Option<String>> = peers
        .iter()
        .map(|peer| {
            peer.as_ref()
                .map(|host| format!("{}{}", super::HOST_SCHEME, host.name))
        })
        .collect();
    let outputs = futures_join(
        targets
            .clone()
            .into_iter()
            .zip(peers)
            .map(|(target, peer)| {
                let mut list_args = vec!["list".to_string()];
                list_args.extend(args.clone());
                if json {
                    list_args.push("--json".into());
                }
                let exe = exe.clone();
                let bs = bs.clone();
                async move {
                    match (target, peer) {
                        (Some(target), Some(peer)) => {
                            unless_offline(&peer, crate::remote::capture(&bs, &target, &list_args))
                                .await
                        }
                        _ => tokio::process::Command::new(exe)
                            .args(&list_args)
                            .stdin(std::process::Stdio::null())
                            .output()
                            .await
                            .map(RemoteOutput::from)
                            .map_err(Into::into),
                    }
                }
            }),
    )
    .await;
    let mut listing = merge_listings(&targets, outputs, json);
    if let Some(max) = cmd_max {
        for row in &mut listing.rows {
            truncate_row_cmd(row, max);
        }
    }
    for error in &listing.errors {
        eprintln!("babysit: {error}");
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&listing.rows)?);
    } else {
        print!("{}", listing.text);
    }
    if !listing.errors.is_empty() {
        bail!("some hosts could not be listed");
    }
    Ok(())
}

/// Shorten the `cmd` array of a `list --json` row as
/// [`crate::session::truncate_cmd`] does; other fields are left alone.
fn truncate_row_cmd(row: &mut serde_json::Value, max: usize) {
    let Some(cmd) = row.get_mut("cmd").and_then(|cmd| cmd.as_array_mut()) else {
        return;
    };
    for arg in cmd {
        if let serde_json::Value::String(text) = arg {
            crate::session::truncate_cmd(std::slice::from_mut(text), max);
        }
    }
}

/// The merged `list` of several hosts.
#[derive(Debug, Default)]
struct Listing {
    /// `--json`: every host's rows, each with a `host` field.
    rows: Vec<serde_json::Value>,
    /// Without `--json`: each host's table under a `== <host>` line.
    text: String,
    /// One line per host that could not be listed.
    errors: Vec<String>,
}

/// Merge the `list` outputs of `targets` (`None`: this host). A host whose
/// transport fails, whose `list` fails, or whose output does not parse is
/// reported and skipped; the other hosts are still listed.
fn merge_listings(
    targets: &[Option<String>],
    outputs: Vec<Result<RemoteOutput>>,
    json: bool,
) -> Listing {
    let mut listing = Listing::default();
    for (target, output) in targets.iter().zip(outputs) {
        let label = target.clone().unwrap_or_else(|| "local".into());
        let output = match output {
            Ok(output) if output.success() => output,
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                listing
                    .errors
                    .push(format!("{label}: {}", one_line(&stderr)));
                continue;
            }
            Err(error) => {
                listing.errors.push(format!("{label}: {error:#}"));
                continue;
            }
        };
        if json {
            match serde_json::from_slice::<Vec<serde_json::Value>>(&output.stdout) {
                Ok(rows) => {
                    for mut row in rows {
                        row["host"] = serde_json::Value::String(label.clone());
                        listing.rows.push(row);
                    }
                }
                Err(error) => {
                    listing
                        .errors
                        .push(format!("{label}: invalid list output: {error}"));
                }
            }
        } else {
            listing.text.push_str(&format!("== {label}\n"));
            listing
                .text
                .push_str(&String::from_utf8_lossy(&output.stdout));
        }
    }
    listing
}

type PeerVerdict = Result<(String, Result<(), String>), String>;

async fn check_peer(shared: &Shared, device: &Device, ip: std::net::IpAddr) -> PeerVerdict {
    let this = self_node(shared, device, PEER_CHECK_TIMEOUT)
        .await
        .map_err(|error| format!("reading own node: {error:#}"))?;
    let peer = device
        .peer_by_tailnet_ip(ip)
        .await
        .map_err(|error| format!("looking up peer: {error}"))?;
    let name = peer
        .as_ref()
        .map(|p| p.hostname.clone())
        .unwrap_or_default();
    let peer_identity = peer.as_ref().map(identity);
    Ok((
        name,
        super::authorize(&identity(&this), peer_identity.as_ref()),
    ))
}

async fn local_loop(listener: UnixListener, shared: Arc<Shared>) {
    accept_loop(
        || listener.accept(),
        |(stream, _)| {
            let shared = shared.clone();
            tokio::spawn(async move {
                if let Err(error) = handle_local(stream, &shared).await {
                    log(format!("local request: {error:#}"));
                }
            });
        },
    )
    .await
}

/// Pause after a failed accept. When serve is out of file descriptors, the
/// pending connection stays in the backlog and every accept fails at once.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(200);

/// Accept connections forever and hand each to `handle`. A failed accept is
/// logged once per run of failures and followed by a short pause, so serve
/// does not spin on a core while it is starved of descriptors.
async fn accept_loop<T, F, Fut>(mut accept: F, mut handle: impl FnMut(T)) -> !
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<T>>,
{
    let mut failing = false;
    loop {
        match accept().await {
            Ok(connection) => {
                failing = false;
                handle(connection);
            }
            Err(error) => {
                if !failing {
                    log(format!("local accept failed: {error}; retrying"));
                    failing = true;
                }
                tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
            }
        }
    }
}

/// How long a local client may take to send its request line, so one that
/// never sends it does not hold a task and a descriptor (as in `control`).
const LOCAL_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// The request line of a local client, within [`LOCAL_REQUEST_TIMEOUT`].
async fn read_local_request<R>(stream: &mut R) -> Result<Option<String>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    tokio::time::timeout(LOCAL_REQUEST_TIMEOUT, frame::read_line(stream))
        .await
        .context("timed out waiting for the request")?
}

async fn handle_local(mut stream: UnixStream, shared: &Arc<Shared>) -> Result<()> {
    let Some(line) = read_local_request(&mut stream).await? else {
        return Ok(());
    };
    match serde_json::from_str::<LocalRequest>(&line)? {
        LocalRequest::Status => {
            let status = shared.status.lock().unwrap().clone();
            frame::write_line(&mut stream, &status).await
        }
        LocalRequest::Hosts => {
            let hosts = match shared.device() {
                Some(device) => list_hosts(shared, &device)
                    .await
                    .map_err(|e| format!("{e:#}")),
                None => Err("the tailnet node is restarting; try again".into()),
            };
            frame::write_line(&mut stream, &hosts).await
        }
        LocalRequest::Events(request) => {
            let refused = shared.feed.refuses(&request);
            let reply = ExecReply {
                ok: refused.is_none(),
                error: refused,
                queued: false,
            };
            frame::write_line(&mut stream, &reply).await?;
            if !reply.ok {
                return Ok(());
            }
            // An error here is the client going away.
            let _ = shared.feed.serve(stream, &request).await;
            Ok(())
        }
        LocalRequest::Exec { peer, bulk } => {
            // Held until the relay ends.
            let _turn = if bulk {
                match bulk_turn(&mut stream, &shared.bulk).await? {
                    Some(turn) => Some(turn),
                    None => return Ok(()),
                }
            } else {
                None
            };
            let Some(dialed) = unless_closed(&stream, dial(shared, &peer)).await else {
                log(format!(
                    "dial to {peer} abandoned: the local client went away"
                ));
                return Ok(());
            };
            let remote = match dialed {
                Ok(remote) => remote,
                Err(error) => {
                    let reply = ExecReply {
                        ok: false,
                        error: Some(format!("{error:#}")),
                        queued: false,
                    };
                    return frame::write_line(&mut stream, &reply).await;
                }
            };
            frame::write_line(
                &mut stream,
                &ExecReply {
                    ok: true,
                    ..Default::default()
                },
            )
            .await?;
            relay(stream, remote).await;
            Ok(())
        }
    }
}

/// Waits for a turn among the bulk connections, first come first served, and
/// tells the client about the wait. `None`: the client went away, and its
/// place in the queue is free.
async fn bulk_turn<'a>(
    stream: &mut UnixStream,
    turns: &'a tokio::sync::Semaphore,
) -> Result<Option<tokio::sync::SemaphorePermit<'a>>> {
    let queued = ExecReply {
        queued: true,
        ..Default::default()
    };
    // One `acquire` for the whole wait: it holds the place in the queue.
    let mut turn = std::pin::pin!(turns.acquire());
    let mut waited = false;
    loop {
        // The first look does not wait, so a free turn costs no reply.
        let limit = if waited {
            QUEUED_INTERVAL
        } else {
            Duration::ZERO
        };
        match unless_closed(stream, tokio::time::timeout(limit, turn.as_mut())).await {
            None => return Ok(None),
            Some(Ok(permit)) => {
                if waited {
                    // The dial gets the client's whole reply timeout.
                    frame::write_line(stream, &queued).await?;
                }
                return Ok(Some(permit?));
            }
            Some(Err(_)) => {
                waited = true;
                frame::write_line(stream, &queued).await?;
            }
        }
    }
}

/// Run `work` unless the local client closes `stream` first; then drop
/// `work` and return `None`. A client sends nothing while it waits for its
/// answer, so the socket turns readable only when the client is gone (for
/// example after its own timeout). Dropping a dial also drops its pending
/// connect, so the peer is not left with a connection nobody uses.
async fn unless_closed<T>(
    stream: &UnixStream,
    work: impl std::future::Future<Output = T>,
) -> Option<T> {
    let closed = async {
        match stream.ready(tokio::io::Interest::READABLE).await {
            Ok(ready) if !ready.is_read_closed() => std::future::pending().await,
            _ => {}
        }
    };
    tokio::select! {
        output = work => Some(output),
        () = closed => None,
    }
}

/// Relays an exec connection between the local helper and the peer until
/// either side ends, then drops both.
///
/// The exec protocol carries its own end (the exit frame), and each side
/// shuts its write half only when it is done with the connection, so there
/// is nothing left to wait for once one direction ends. Waiting for both
/// (`copy_bidirectional`) leaked every connection whose peer never delivered
/// EOF over the tailnet: the helper had exited, but the task, the Unix
/// socket and the tailnet stream stayed until the file descriptor limit
/// was reached and serve refused all local requests.
async fn relay<L, R>(local: L, remote: R)
where
    L: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut local_read, mut local_write) = tokio::io::split(local);
    let (mut remote_read, mut remote_write) = tokio::io::split(remote);
    // Errors are just one side going away.
    tokio::select! {
        _ = tokio::io::copy(&mut local_read, &mut remote_write) => {}
        _ = tokio::io::copy(&mut remote_read, &mut local_write) => {}
    }
}

/// How long a dial may take to find the peer. With [`CONNECT_TIMEOUT`], a
/// dial answers the client within 28 seconds, before `remote::verify` and
/// `remote::capture` give up on the transport (30 seconds), so their
/// callers see why the dial failed.
const PEER_LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

async fn dial(shared: &Arc<Shared>, peer: &str) -> Result<tailscale::netstack::TcpStream> {
    let (listening, auth) = {
        let status = shared.status.lock().unwrap();
        (status.listening, status.auth.clone())
    };
    if !listening {
        bail!("this node is not on the tailnet yet (auth: {auth}); run `babysit tailnet login`");
    }
    let device = shared
        .device()
        .context("the tailnet node is restarting; try again")?;
    let (this, peers) = tokio::time::timeout(PEER_LOOKUP_TIMEOUT, async {
        Ok::<_, anyhow::Error>((
            self_node(shared, &device, PEER_LOOKUP_TIMEOUT).await?,
            device.peers().await?,
        ))
    })
    .await
    .context("timed out looking up the peer")??;
    let node = select_peer(
        &identity(&this),
        peer,
        &peers,
        |node| node.matches_name(peer),
        identity,
    )?
    .clone();
    let ip = node.tailnet_address.ipv4.addr();
    match tokio::time::timeout(CONNECT_TIMEOUT, device.tcp_connect((ip, PORT).into())).await {
        Ok(Ok(stream)) => {
            shared.connect_timeouts.connected();
            Ok(stream)
        }
        Ok(Err(error)) => {
            Err(anyhow::Error::new(error).context(format!("connecting to {peer} ({ip}:{PORT})")))
        }
        Err(elapsed) => {
            // The health check behind this can take another 20 seconds;
            // the helper gets its answer now.
            let shared = shared.clone();
            let name = peer.to_string();
            tokio::spawn(async move {
                connect_timed_out(&shared, &device, &node, &name).await;
            });
            Err(anyhow::Error::new(elapsed)
                .context(format!("timed out connecting to {peer} ({ip}:{PORT})")))
        }
    }
}

/// The node `name` resolves to: the only peer with that name that passes the
/// owner-only rule ([`super::authorize`]) against this node. Hostnames are not
/// unique on a tailnet (another user's node, or a node shared in, can carry
/// the same name), so a name lookup alone could hand the exec request and
/// everything typed into it to a node this user does not own.
fn select_peer<'a, T>(
    this: &Identity,
    name: &str,
    peers: &'a [T],
    matches: impl Fn(&T) -> bool,
    identity_of: impl Fn(&T) -> Identity,
) -> Result<&'a T> {
    let named: Vec<&T> = peers.iter().filter(|peer| matches(peer)).collect();
    if named.is_empty() {
        bail!("no tailnet node named {name}; is `babysit serve` running and logged in there?");
    }
    let mut refusal = None;
    let mut owned = Vec::new();
    for peer in named {
        match super::authorize(this, Some(&identity_of(peer))) {
            Ok(()) => owned.push(peer),
            Err(reason) => {
                refusal.get_or_insert(reason);
            }
        }
    }
    match owned.as_slice() {
        [peer] => Ok(peer),
        [] => bail!(
            "refusing to connect to {name}: {}; babysit only connects to untagged nodes of the same Tailscale user",
            refusal.unwrap_or_default()
        ),
        several => bail!(
            "{} of your tailnet nodes are named {name}; remove the stale one from the tailnet or give one another name (`babysit serve --hostname`)",
            several.len()
        ),
    }
}

/// A connection to a peer timed out. A node whose runtime is partly dead
/// (see `health`) still answers the health probe but times out every
/// connection, so timeouts to several peers that persist rebuild it.
/// Timeouts with another explanation are not counted (see `ConnectTimeouts`
/// for the guards).
async fn connect_timed_out(shared: &Shared, device: &Device, node: &NodeInfo, peer: &str) {
    if online(node) == Some(false) {
        return; // The peer is gone; timing out is expected.
    }
    if runtime_answers(device).await.is_err() {
        return; // The health check restarts this node anyway.
    }
    if shared.connect_timeouts.timed_out(peer, Instant::now()) {
        let reason = format!("connections to peers keep timing out (last: {peer})");
        if shared.degraded.report(reason.clone()) {
            log(format!("{reason}; restarting the node"));
        }
    }
}

async fn connect_local(bs: &Babysit) -> Result<UnixStream> {
    UnixStream::connect(bs.serve_socket_path()).await.map_err(|_| {
        anyhow::anyhow!(
            "babysit serve is not running on this machine; start it with `babysit serve install` (or `babysit serve`)"
        )
    })
}

/// Run `babysit <args>` on the tailnet host `name` (`ts://<name>`) through
/// the local serve, in this process: `stdin` (when given) feeds the remote
/// command, and its output goes to `stdout` and `stderr`. Returns the remote
/// exit code, or 255 on any transport failure (reported on `stderr`).
/// Without `stdin` nothing local is read and the remote command gets EOF at
/// once (see `remote::RemoteStdin`). A `bulk` call waits for its turn among
/// this machine's bulk connections (see [`BULK_CONNECTIONS`]).
pub async fn exec_remote<I, O, E>(
    bs: &Babysit,
    name: &str,
    args: Vec<String>,
    bulk: bool,
    stdin: Option<I>,
    stdout: O,
    mut stderr: E,
) -> i32
where
    I: tokio::io::AsyncRead + Unpin + Send + 'static,
    O: tokio::io::AsyncWrite + Unpin,
    E: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt;
    let peer = super::node_name(name);
    let stream = match open_exec(bs, &peer, bulk).await {
        Ok(stream) => stream,
        Err(error) => {
            let message = format!("babysit: tailnet: {error:#}\n");
            let _ = stderr.write_all(message.as_bytes()).await;
            let _ = stderr.flush().await;
            return TRANSPORT_FAILURE;
        }
    };
    let header = ExecHeader {
        version: PROTOCOL_VERSION,
        args,
        term: std::env::var("TERM").ok(),
        compress: vec![super::compress::ZSTD.into()],
        stdin_credit: true,
    };
    exec::client(stream, &header, stdin, stdout, stderr, Keepalive::default()).await
}

/// `__tailnet-exec <name> -- <args>`: [`exec_remote`] on this process's
/// stdio. babysit itself no longer starts it (`--host ts://` runs the exec
/// client in-process); it stays for babysit processes that were started
/// before an upgrade and still spawn it.
pub async fn exec_helper(bs: &Babysit, name: &str, args: Vec<String>, forward_stdin: bool) -> i32 {
    exec_remote(
        bs,
        name,
        args,
        false,
        forward_stdin.then(tokio::io::stdin),
        tokio::io::stdout(),
        tokio::io::stderr(),
    )
    .await
}

async fn open_exec(bs: &Babysit, peer: &str, bulk: bool) -> Result<UnixStream> {
    let request = LocalRequest::Exec {
        peer: peer.into(),
        bulk,
    };
    let (mut stream, line) = local_request(bs, &request, EXEC_REPLY_TIMEOUT).await?;
    let mut reply: ExecReply = serde_json::from_str(&line)?;
    while reply.queued {
        let line = read_reply(&mut stream, EXEC_REPLY_TIMEOUT).await?;
        reply = serde_json::from_str(&line)?;
    }
    if !reply.ok {
        bail!("{}", reply.error.unwrap_or_else(|| "dial failed".into()));
    }
    Ok(stream)
}

/// Ask the local serve for its status.
pub async fn status(bs: &Babysit) -> Result<Status> {
    let (_, line) = local_request(bs, &LocalRequest::Status, STATUS_REPLY_TIMEOUT).await?;
    Ok(serde_json::from_str(&line)?)
}

/// This machine as other babysit machines address it (`ts://<name>`, the
/// form `babysit hosts` lists), once its node listens on the tailnet.
/// Derived from the node name, which peers dial, so an older serve works too.
pub fn self_host(status: &Status) -> Option<String> {
    if !status.listening {
        return None;
    }
    super::host_from_node(&status.node).map(|name| format!("{}{name}", super::HOST_SCHEME))
}

pub fn print_status(status: &Status) {
    println!("node:      {}", status.node);
    if let Some(host) = self_host(status) {
        println!("host:      {host}");
    }
    println!("version:   {}", status.version);
    println!("auth:      {}", status.auth);
    if let Some(url) = &status.login_url {
        println!("login:     {url}");
    }
    match (&status.ipv4, status.listening) {
        (Some(ip), true) => println!("listening: {ip}:{PORT}"),
        _ => println!("listening: no"),
    }
}

/// `babysit tailnet status`.
pub async fn status_command(bs: &Babysit, json: bool) -> Result<()> {
    let status = status(bs).await?;
    if json {
        let mut value = serde_json::to_value(&status)?;
        if let Some(host) = self_host(&status) {
            value["host"] = serde_json::Value::String(host);
        }
        // This host's label and description (`babysit host-label`,
        // `babysit host-description`), null without one.
        value["label"] = crate::host::read(bs, crate::host::Field::Label).into();
        value["description"] = crate::host::read(bs, crate::host::Field::Description).into();
        println!("{}", serde_json::to_string(&value)?);
    } else {
        print_status(&status);
    }
    Ok(())
}

/// `babysit tailnet login`: print the login URL and wait until the node is
/// on the tailnet.
pub async fn login_command(bs: &Babysit) -> Result<()> {
    let mut shown: Option<String> = None;
    loop {
        let status = status(bs).await?;
        if status.listening {
            println!(
                "{} is on the tailnet at {}",
                status.node,
                status.ipv4.as_deref().unwrap_or("?")
            );
            return Ok(());
        }
        match status.auth.as_str() {
            "key_rejected" => bail!("the control server rejected TS_AUTHKEY"),
            "needs_login" => {
                if let Some(url) = &status.login_url
                    && shown.as_ref() != Some(url)
                {
                    println!(
                        "Open this URL to add {} to your tailnet:\n  {url}",
                        status.node
                    );
                    shown = Some(url.clone());
                }
            }
            _ => {}
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// A gateway holds a few descriptors per relayed connection; launchd starts
/// services with a soft limit of 256 open files. Raise the soft limit to the
/// hard limit (capped, as macOS rejects `RLIM_INFINITY` here).
fn raise_open_file_limit() {
    use nix::sys::resource::{Resource, getrlimit, setrlimit};
    if let Ok((soft, hard)) = getrlimit(Resource::RLIMIT_NOFILE) {
        let target = hard.min(65_536);
        if target > soft {
            let _ = setrlimit(Resource::RLIMIT_NOFILE, target, hard);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Sets its flag when dropped.
    struct DropFlag(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// A dial whose local client gave up is dropped (with its pending
    /// connect) instead of running to completion for nobody.
    #[tokio::test]
    async fn work_is_dropped_when_the_local_client_leaves() {
        let (serve_end, client_end) = UnixStream::pair().unwrap();
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = DropFlag(dropped.clone());
        let work = async move {
            let _flag = flag;
            std::future::pending::<()>().await
        };
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(client_end);
        });
        let result = tokio::time::timeout(Duration::from_secs(5), unless_closed(&serve_end, work))
            .await
            .expect("the work outlived its client");
        assert!(result.is_none());
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    fn shared() -> Arc<Shared> {
        let now = Instant::now();
        Arc::new(Shared {
            device: std::sync::RwLock::new(None),
            status: Mutex::new(Status {
                node: "babysit-here".into(),
                version: String::new(),
                auth: "connecting".into(),
                login_url: None,
                ipv4: None,
                listening: false,
            }),
            exe: PathBuf::new(),
            started: now,
            degraded: Arc::new(Degraded::new()),
            connect_timeouts: ConnectTimeouts::new(now, CONNECT_TIMEOUT_REBUILD_WINDOW),
            self_node: Mutex::new(None),
            control: Mutex::new(ControlLookups::default()),
            feed: crate::feed::Feed::new(),
            bulk: tokio::sync::Semaphore::new(BULK_CONNECTIONS),
        })
    }

    /// Sends `request` to a serve that is not on the tailnet, so a request
    /// that gets as far as its dial is answered with an error.
    async fn request(shared: &Arc<Shared>, request: &str) -> UnixStream {
        let (serve_end, mut client) = UnixStream::pair().unwrap();
        let shared = shared.clone();
        tokio::spawn(async move { handle_local(serve_end, &shared).await });
        client
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        client
    }

    async fn reply(client: &mut UnixStream) -> ExecReply {
        let line = read_reply(client, Duration::from_secs(5)).await.unwrap();
        serde_json::from_str(&line).unwrap()
    }

    const BULK: &str = r#"{"op":"exec","peer":"babysit-box","bulk":true}"#;

    /// With every bulk turn taken, a bulk request waits (and is told so)
    /// until a turn is free, while other requests, among them those of a
    /// client that does not know `bulk`, are dialed at once.
    #[tokio::test]
    async fn only_bulk_connections_wait_for_a_turn() {
        let shared = shared();
        let mut free = request(&shared, BULK).await;
        assert!(!reply(&mut free).await.queued, "a free turn needs no wait");

        let taken = shared
            .bulk
            .acquire_many(BULK_CONNECTIONS as u32)
            .await
            .unwrap();
        let mut bulk = request(&shared, BULK).await;
        assert!(reply(&mut bulk).await.queued);
        let mut small = request(&shared, r#"{"op":"exec","peer":"babysit-box"}"#).await;
        let answer = reply(&mut small).await;
        assert!(!answer.queued && answer.error.is_some(), "{answer:?}");

        drop(taken);
        assert!(reply(&mut bulk).await.queued, "the dial starts now");
        let answer = reply(&mut bulk).await;
        assert!(!answer.queued && answer.error.is_some(), "{answer:?}");
    }

    /// Turns are given in the order of the requests, and a client that
    /// leaves while it waits does not take one.
    #[tokio::test]
    async fn a_bulk_client_that_leaves_frees_its_place() {
        let turns = tokio::sync::Semaphore::new(1);
        let taken = turns.acquire().await.unwrap();
        let (mut gone, gone_client) = UnixStream::pair().unwrap();
        let (mut next, _next_client) = UnixStream::pair().unwrap();
        let first = bulk_turn(&mut gone, &turns);
        let second = bulk_turn(&mut next, &turns);
        let leave = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(gone_client);
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(taken);
        };
        let (first, second, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(first, second, leave)
        })
        .await
        .unwrap();
        assert!(first.unwrap().is_none());
        assert!(second.unwrap().is_some());
    }

    /// While the client waits, the work runs to completion.
    #[tokio::test]
    async fn work_completes_while_the_local_client_waits() {
        let (serve_end, _client_end) = UnixStream::pair().unwrap();
        let work = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            7
        };
        assert_eq!(unless_closed(&serve_end, work).await, Some(7));
    }

    #[test]
    fn state_dir_is_prepared_on_a_fresh_root() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("babysit-serve-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let bs = Babysit::new(base.join(".babysit"));
        let dir = prepare_state_dir(&bs).unwrap();
        assert_eq!(dir, bs.root().join("tailnet"));
        for private in [bs.root(), dir.as_path()] {
            assert_eq!(
                std::fs::metadata(private).unwrap().permissions().mode() & 0o077,
                0,
                "{} is private",
                private.display()
            );
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Errors and usage go on indented lines, so long ones do not widen the
    /// STATUS column and push the descriptions away.
    #[test]
    fn hosts_table_keeps_errors_and_usage_off_the_columns() {
        let row = |name: &str, online, probe, usage| HostRow {
            host: format!("ts://{name}"),
            name: Some(name.into()),
            node: format!("babysit-{name}"),
            ipv4: Some("100.64.0.2".into()),
            online,
            is_self: false,
            probe,
            usage,
        };
        let info = |label: Option<&str>, description: Option<&str>| crate::remote::RemoteInfo {
            protocol: crate::remote::REMOTE_PROTOCOL,
            version: "0.41.0".into(),
            label: label.map(Into::into),
            description: description.map(Into::into),
        };
        let rows = [
            HostRow {
                is_self: true,
                ..row("me", Some(true), Ok(info(None, None)), None)
            },
            row(
                "t4",
                Some(true),
                Ok(info(Some("T4 box"), Some("GPU tests"))),
                Some(Err(anyhow::anyhow!("babysit there is older"))),
            ),
            row(
                "far",
                None,
                Err(anyhow::anyhow!("timed out connecting to babysit-far")),
                Some(Err(anyhow::anyhow!("not reachable"))),
            ),
            row("gone", Some(false), Err(anyhow::anyhow!("offline")), None),
        ];
        assert_eq!(
            hosts_table(&rows),
            "HOST                 LABEL   ADDRESS          STATUS               DESCRIPTION\n\
             ts://me (this host)  -       100.64.0.2       ok (babysit 0.41.0)  -\n\
             ts://t4              T4 box  100.64.0.2       ok (babysit 0.41.0)  GPU tests\n\
             \x20   usage unavailable: babysit there is older\n\
             ts://far             -       100.64.0.2       unreachable          -\n\
             \x20   timed out connecting to babysit-far\n\
             ts://gone            -       100.64.0.2       offline              -\n"
        );
    }

    fn node(name: &str, user: i64, tagged: bool) -> (String, Identity) {
        (name.to_string(), Identity { user, tagged })
    }

    fn pick<'a>(
        this: &Identity,
        name: &str,
        peers: &'a [(String, Identity)],
    ) -> Result<&'a (String, Identity)> {
        select_peer(
            this,
            name,
            peers,
            |peer| peer.0 == name,
            |peer| peer.1.clone(),
        )
    }

    #[tokio::test]
    async fn offline_hosts_are_not_contacted() {
        let host = |online| Host {
            name: "box".into(),
            node: "babysit-box".into(),
            ipv4: "100.64.0.1".into(),
            online,
        };
        let offline = unless_offline(&host(Some(false)), async {
            panic!("an offline host was contacted");
            #[allow(unreachable_code)]
            Ok(())
        })
        .await;
        assert_eq!(offline.unwrap_err().to_string(), "offline");
        // Online, or not known yet: contacted.
        for online in [Some(true), None] {
            assert_eq!(
                unless_offline(&host(online), async { Ok(7) })
                    .await
                    .unwrap(),
                7
            );
        }
    }

    #[test]
    fn truncate_row_cmd_shortens_only_long_cmd_strings() {
        let mut row = serde_json::json!({
            "id": "abcdefgh",
            "cmd": ["sh", "-c", "echo one two"],
            "host": "ts://box",
        });
        truncate_row_cmd(&mut row, 4);
        assert_eq!(
            row,
            serde_json::json!({
                "id": "abcdefgh",
                "cmd": ["sh", "-c", "echo…"],
                "host": "ts://box",
            })
        );
        let mut odd = serde_json::json!({"cmd": "not an array"});
        truncate_row_cmd(&mut odd, 1);
        assert_eq!(odd, serde_json::json!({"cmd": "not an array"}));
    }

    /// `ts://` names resolve only to nodes this node may talk to: another
    /// user's (or a tagged) node with the same name is never dialed, and two
    /// owned nodes with one name are an error rather than a guess.
    #[test]
    fn dial_resolves_names_among_owned_peers_only() {
        let me = Identity {
            user: 1,
            tagged: false,
        };
        // Another user's node first (as the name index would return it).
        let peers = [
            node("babysit-devbox", 2, false),
            node("babysit-devbox", 1, false),
            node("babysit-other", 1, false),
        ];
        let chosen = pick(&me, "babysit-devbox", &peers).unwrap();
        assert!(std::ptr::eq(chosen, &peers[1]));

        let foreign = [node("babysit-devbox", 2, false)];
        let error = format!("{:#}", pick(&me, "babysit-devbox", &foreign).unwrap_err());
        assert!(error.contains("different user"), "{error}");
        assert!(error.contains("same Tailscale user"), "{error}");

        let tagged = [node("babysit-devbox", 1, true)];
        let error = format!("{:#}", pick(&me, "babysit-devbox", &tagged).unwrap_err());
        assert!(error.contains("tagged"), "{error}");

        let twice = [
            node("babysit-devbox", 1, false),
            node("babysit-devbox", 1, false),
        ];
        let error = format!("{:#}", pick(&me, "babysit-devbox", &twice).unwrap_err());
        assert!(error.contains("2 of your tailnet nodes"), "{error}");

        let error = format!("{:#}", pick(&me, "babysit-none", &peers).unwrap_err());
        assert!(
            error.contains("no tailnet node named babysit-none"),
            "{error}"
        );

        let tagged_me = Identity {
            user: 1,
            tagged: true,
        };
        let error = format!(
            "{:#}",
            pick(&tagged_me, "babysit-devbox", &peers).unwrap_err()
        );
        assert!(error.contains("this node is tagged"), "{error}");
    }

    /// An accept that keeps failing (EMFILE) is retried after a pause, not in
    /// a busy loop, and a later success is handled.
    #[tokio::test(start_paused = true)]
    async fn a_failing_accept_is_retried_after_a_pause() {
        let mut calls = 0;
        let mut handled = Vec::new();
        let accepting = accept_loop(
            || {
                calls += 1;
                let result = if calls < 50 {
                    Err(std::io::Error::from_raw_os_error(nix::libc::EMFILE))
                } else {
                    Ok(calls)
                };
                async move { result }
            },
            |connection| handled.push(connection),
        );
        let _ = tokio::time::timeout(Duration::from_secs(1), accepting).await;
        assert!(calls <= 6, "{calls} accepts in one second");
        assert!(handled.is_empty());
    }

    /// Connections are accepted while a health check waits for control, and
    /// the health check's error ends the loop.
    #[tokio::test(start_paused = true)]
    async fn a_slow_health_check_does_not_hold_up_accepts() {
        let started = tokio::time::Instant::now();
        let mut accepted = Vec::new();
        let mut next = 0;
        let health = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            anyhow::anyhow!("control does not answer")
        };
        let error = accept_while_healthy(
            || {
                next += 1;
                let n = next;
                async move {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    Ok::<_, std::io::Error>(n)
                }
            },
            health,
            |n| accepted.push((n, started.elapsed())),
        )
        .await;
        assert_eq!(error.to_string(), "control does not answer");
        assert_eq!(accepted.first(), Some(&(1, Duration::from_secs(1))));
        assert_eq!(accepted.len(), 4, "{accepted:?}");
    }

    /// A failing accept pauses, but the health check still ends the loop.
    #[tokio::test(start_paused = true)]
    async fn a_failing_accept_does_not_hide_the_health_check() {
        let health = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            anyhow::anyhow!("stopped")
        };
        let error = tokio::time::timeout(
            Duration::from_secs(1),
            accept_while_healthy(
                || async { Err::<(), _>(std::io::Error::from_raw_os_error(nix::libc::EMFILE)) },
                health,
                |()| {},
            ),
        )
        .await
        .expect("the loop outlived its health check");
        assert_eq!(error.to_string(), "stopped");
    }

    /// A local client that never sends its request is dropped.
    #[tokio::test(start_paused = true)]
    async fn a_silent_local_client_is_dropped() {
        let (mut server_end, _client) = tokio::io::duplex(64);
        let error = read_local_request(&mut server_end).await.unwrap_err();
        assert!(format!("{error:#}").contains("timed out"), "{error:#}");
        let (mut server_end, mut client) = tokio::io::duplex(64);
        client.write_all(b"{\"op\":\"status\"}\n").await.unwrap();
        let line = read_local_request(&mut server_end).await.unwrap();
        assert_eq!(line.as_deref(), Some("{\"op\":\"status\"}"));
    }

    /// One serve at a time, and a restarted image takes over the lock its
    /// previous image handed it.
    #[test]
    fn the_instance_lock_admits_one_serve() {
        let dir = std::env::temp_dir().join(format!(
            "babysit-serve-lock-{}-{}",
            std::process::id(),
            crate::session::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(LOCK_FILE);
        let first = InstanceLock::acquire_with(&path, None).unwrap();
        let error = InstanceLock::acquire_with(&path, None).err().unwrap();
        assert!(error.to_string().contains("already running"), "{error:#}");
        // What `restart_process` hands over: the same open file. (Dup'ed
        // close-on-exec: commands that tests start in parallel must not
        // inherit the lock; the new image marks it so anyway.)
        use nix::fcntl::{FcntlArg, FdFlag, fcntl};
        let handed = fcntl(first.fd(), FcntlArg::F_DUPFD_CLOEXEC(3)).unwrap();
        let taken = InstanceLock::acquire_with(&path, Some(handed)).unwrap();
        assert_eq!(taken.fd(), handed);
        // A variable that names some other descriptor is ignored, but the
        // descriptor is made close-on-exec and left open.
        let other = std::fs::File::open(std::env::temp_dir()).unwrap();
        use std::os::fd::AsRawFd;
        let cloexec = |fd| {
            FdFlag::from_bits_truncate(fcntl(fd, FcntlArg::F_GETFD).unwrap())
                .contains(FdFlag::FD_CLOEXEC)
        };
        fcntl(other.as_raw_fd(), FcntlArg::F_SETFD(FdFlag::empty())).unwrap();
        assert!(InstanceLock::acquire_with(&path, Some(other.as_raw_fd())).is_err());
        assert!(cloexec(other.as_raw_fd()));
        drop((first, taken));
        InstanceLock::acquire_with(&path, None).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn output(code: i32, stdout: &str, stderr: &str) -> RemoteOutput {
        RemoteOutput {
            code,
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    /// One host with unparseable `list --json` output is reported like any
    /// other failing host; the rows of the others are still listed.
    #[test]
    fn one_bad_host_does_not_hide_the_others() {
        let targets = [
            None,
            Some("ts://old".to_string()),
            Some("ts://down".to_string()),
            Some("ts://box".to_string()),
        ];
        let outputs = vec![
            Ok(output(0, r#"[{"id":"a"}]"#, "")),
            Ok(output(0, "motd\n[]", "")),
            Ok(output(255, "", "babysit: tailnet: no route\n")),
            Ok(output(0, r#"[{"id":"b"}]"#, "")),
        ];
        let listing = merge_listings(&targets, outputs, true);
        let hosts: Vec<_> = listing
            .rows
            .iter()
            .map(|row| (row["id"].as_str().unwrap(), row["host"].as_str().unwrap()))
            .collect();
        assert_eq!(hosts, [("a", "local"), ("b", "ts://box")]);
        assert_eq!(listing.errors.len(), 2, "{:?}", listing.errors);
        assert!(listing.errors[0].starts_with("ts://old: invalid list output"));
        assert_eq!(listing.errors[1], "ts://down: babysit: tailnet: no route");

        let outputs = vec![Ok(output(0, "ID\na\n", "")), Ok(output(0, "ID\nb\n", ""))];
        let listing = merge_listings(&targets[..2], outputs, false);
        assert_eq!(listing.text, "== local\nID\na\n== ts://old\nID\nb\n");
        assert!(listing.errors.is_empty());
    }

    /// The local helper exits while the peer never sends EOF (as a tailnet
    /// stream can): the relay must end and drop both sides anyway.
    #[tokio::test]
    async fn relay_ends_when_the_local_side_closes() {
        let (local, mut helper) = tokio::io::duplex(1024);
        let (remote, mut peer) = tokio::io::duplex(1024);
        let task = tokio::spawn(relay(local, remote));
        helper.write_all(b"request").await.unwrap();
        let mut buf = [0u8; 7];
        peer.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"request");
        peer.write_all(b"reply").await.unwrap();
        let mut buf = [0u8; 5];
        helper.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"reply");
        drop(helper); // the helper exits; `peer` stays open
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("relay kept a finished connection open")
            .unwrap();
        // The relay dropped its end of the peer connection.
        let mut rest = Vec::new();
        assert_eq!(peer.read_to_end(&mut rest).await.unwrap(), 0);
    }

    /// Starting the node while control is unreachable (as on a machine
    /// without network) must not hang, and the node must keep trying until
    /// control answers again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_node_started_offline_reaches_control_once_it_is_back() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        // Nothing listens on this port, so every connection is refused.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let config = tailscale::Config {
            control_server_url: format!("http://127.0.0.1:{port}/").parse().unwrap(),
            ..Default::default()
        };
        let device = tokio::time::timeout(Duration::from_secs(20), Device::new(&config, None))
            .await
            .expect("starting the node hung while control was unreachable")
            .expect("starting the node failed");
        // Let a few attempts fail, then bring control back.
        tokio::time::sleep(Duration::from_secs(3)).await;
        let control = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(45), control.accept())
            .await
            .expect("the node stopped trying to reach control")
            .unwrap();
        drop(device);
    }

    /// The peer finishes first: everything it sent reaches the helper.
    #[tokio::test]
    async fn relay_delivers_the_peer_output_before_ending() {
        let (local, mut helper) = tokio::io::duplex(64);
        let (remote, mut peer) = tokio::io::duplex(64);
        let task = tokio::spawn(relay(local, remote));
        let payload = vec![7u8; 10_000];
        let writer = {
            let payload = payload.clone();
            tokio::spawn(async move {
                peer.write_all(&payload).await.unwrap();
                peer.shutdown().await.unwrap();
                peer
            })
        };
        let mut got = Vec::new();
        helper.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, payload);
        let _peer = writer.await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
    }
}
