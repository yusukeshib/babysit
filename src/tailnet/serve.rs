//! `babysit serve` (the resident gateway), the `__tailnet-exec` helper, and the
//! `babysit tailnet status|login` clients of its local socket.
//!
//! serve is only a gateway: sessions stay owned by their own workers, so
//! restarting it never touches them.

use super::exec::{self, Keepalive, TRANSPORT_FAILURE};
use super::frame::{self, ExecHeader, PROTOCOL_VERSION};
use super::{ExecReply, Identity, LocalRequest, PORT, Status};
use crate::paths::Babysit;
use anyhow::{Context, Result, bail};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tailscale::{AuthState, Device, NodeInfo};
use tokio::net::{UnixListener, UnixStream};

fn log(message: impl std::fmt::Display) {
    eprintln!(
        "{} babysit serve: {message}",
        chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%z")
    );
}

/// `~/.babysit/tailnet`: the node's key state (private).
pub fn state_dir(bs: &Babysit) -> PathBuf {
    bs.root().join("tailnet")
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
}

impl Shared {
    fn device(&self) -> Option<Arc<Device>> {
        self.device.read().unwrap().clone()
    }

    fn set_device(&self, device: Option<Arc<Device>>) {
        *self.device.write().unwrap() = device;
    }
}

/// How often a listening node is probed; tailscale-rs stops its runtime for
/// good when the control connection fails, and serve then starts a new one.
const HEALTH_INTERVAL: Duration = Duration::from_secs(15);
const RESTART_DELAY: Duration = Duration::from_secs(3);

/// Run the gateway in the foreground until SIGINT/SIGTERM.
pub async fn run(bs: &Babysit, hostname: Option<String>) -> Result<()> {
    let node = match hostname {
        Some(name) => super::node_name(&name),
        None => super::default_node_name()?,
    };
    let socket = bs.serve_socket_path();
    if UnixStream::connect(&socket).await.is_ok() {
        bail!(
            "babysit serve is already running (socket {})",
            socket.display()
        );
    }

    let dir = state_dir(bs);
    crate::control::ensure_private_dir(&dir)?;
    let key_file = dir.join("keys.json");
    let key_state = tailscale::config::load_key_file(&key_file, Default::default())
        .await
        .with_context(|| format!("loading tailnet keys from {}", key_file.display()))?;
    std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("securing {}", key_file.display()))?;
    let mut config = tailscale::Config::from(key_state);
    config.requested_hostname = Some(node.clone());
    config.client_name = Some(format!("babysit/{}", env!("CARGO_PKG_VERSION")));
    let auth_key = std::env::var("TS_AUTHKEY")
        .ok()
        .filter(|key| !key.is_empty());

    // Both aws-lc-rs and ring are compiled in (see Cargo.toml), so rustls
    // needs an explicit process-wide choice before control connects.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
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
    });

    let listener = bind_local(&socket)?;
    let local = tokio::spawn(local_loop(listener, shared.clone()));
    let supervisor = tokio::spawn(supervise(shared.clone(), config, auth_key));

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
    supervisor.abort();
    local.abort();
    let _ = std::fs::remove_file(&socket);
    log("stopped");
    Ok(())
}

/// Start the node, serve until it dies, and start it again, forever. The key
/// state is reused, so a logged-in node stays logged in across restarts.
async fn supervise(shared: Arc<Shared>, config: tailscale::Config, auth_key: Option<String>) {
    let node = shared.status.lock().unwrap().node.clone();
    loop {
        {
            let mut status = shared.status.lock().unwrap();
            status.auth = "connecting".into();
            status.login_url = None;
            status.ipv4 = None;
            status.listening = false;
        }
        log(format!("starting node {node}"));
        match Device::new(&config, auth_key.clone()).await {
            Ok(device) => {
                let device = Arc::new(device);
                shared.set_device(Some(device.clone()));
                let auth = tokio::spawn(track_auth(shared.clone(), device.clone()));
                let error = serve_node(&shared, &device).await;
                auth.abort();
                shared.set_device(None);
                log(format!("node stopped: {error:#}"));
            }
            Err(error) => log(format!("starting the tailnet node: {error}")),
        }
        tokio::time::sleep(RESTART_DELAY).await;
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
    let mut health = tokio::time::interval(HEALTH_INTERVAL);
    loop {
        let stream = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(stream) => stream,
                Err(error) => {
                    log(format!("accept failed: {error}"));
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            },
            _ = health.tick() => {
                if let Err(error) = probe(device).await {
                    return error.context("tailnet runtime stopped");
                }
                continue;
            }
        };
        let shared = shared.clone();
        let device = device.clone();
        tokio::spawn(async move {
            let remote = stream.remote_addr();
            let verdict = check_peer(&device, remote.ip()).await;
            let peer_name = verdict
                .as_ref()
                .map(|(name, _)| name.clone())
                .unwrap_or_default();
            match verdict.and_then(|(_, result)| result) {
                Ok(()) => {
                    if let Err(error) = exec::serve(stream, &shared.exe, Keepalive::default()).await
                    {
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
}

/// Ask the actors serve depends on (control for the self node, the peer
/// tracker for lookups). tailscale-rs does not restart an actor that panics,
/// so a failed or hung answer means the node must be rebuilt.
async fn probe(device: &Device) -> Result<()> {
    let limit = Duration::from_secs(10);
    tokio::time::timeout(limit, device.self_node())
        .await
        .context("self node lookup hung")??;
    tokio::time::timeout(limit, device.peers())
        .await
        .context("peer list hung")??;
    Ok(())
}

type PeerVerdict = Result<(String, Result<(), String>), String>;

async fn check_peer(device: &Device, ip: std::net::IpAddr) -> PeerVerdict {
    let this = device
        .self_node()
        .await
        .map_err(|error| format!("reading own node: {error}"))?;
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
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        let shared = shared.clone();
        tokio::spawn(async move {
            if let Err(error) = handle_local(stream, &shared).await {
                log(format!("local request: {error:#}"));
            }
        });
    }
}

async fn handle_local(mut stream: UnixStream, shared: &Shared) -> Result<()> {
    let Some(line) = frame::read_line(&mut stream).await? else {
        return Ok(());
    };
    match serde_json::from_str::<LocalRequest>(&line)? {
        LocalRequest::Status => {
            let status = shared.status.lock().unwrap().clone();
            frame::write_line(&mut stream, &status).await
        }
        LocalRequest::Exec { peer } => {
            let remote = match dial(shared, &peer).await {
                Ok(remote) => remote,
                Err(error) => {
                    let reply = ExecReply {
                        ok: false,
                        error: Some(format!("{error:#}")),
                    };
                    return frame::write_line(&mut stream, &reply).await;
                }
            };
            frame::write_line(
                &mut stream,
                &ExecReply {
                    ok: true,
                    error: None,
                },
            )
            .await?;
            let mut remote = remote;
            // Errors here are just one side going away.
            let _ = tokio::io::copy_bidirectional(&mut stream, &mut remote).await;
            Ok(())
        }
    }
}

async fn dial(shared: &Shared, peer: &str) -> Result<tailscale::netstack::TcpStream> {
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
    let node = tokio::time::timeout(Duration::from_secs(10), device.peer_by_name(peer))
        .await
        .context("timed out looking up the peer")??
        .with_context(|| {
            format!("no tailnet node named {peer}; is `babysit serve` running and logged in there?")
        })?;
    let ip = node.tailnet_address.ipv4.addr();
    tokio::time::timeout(
        Duration::from_secs(15),
        device.tcp_connect((ip, PORT).into()),
    )
    .await
    .with_context(|| format!("timed out connecting to {peer} ({ip}:{PORT})"))?
    .with_context(|| format!("connecting to {peer} ({ip}:{PORT})"))
}

async fn connect_local(bs: &Babysit) -> Result<UnixStream> {
    UnixStream::connect(bs.serve_socket_path()).await.map_err(|_| {
        anyhow::anyhow!(
            "babysit serve is not running on this machine; start it with `babysit serve install` (or `babysit serve`)"
        )
    })
}

/// `__tailnet-exec <name> -- <args>`: the ssh stand-in for `ts://<name>`.
/// Returns the remote exit code, or 255 on any transport failure.
pub async fn exec_helper(bs: &Babysit, name: &str, args: Vec<String>) -> i32 {
    let peer = super::node_name(name);
    let stream = match open_exec(bs, &peer).await {
        Ok(stream) => stream,
        Err(error) => {
            eprintln!("babysit: tailnet: {error:#}");
            return TRANSPORT_FAILURE;
        }
    };
    let header = ExecHeader {
        version: PROTOCOL_VERSION,
        args,
        term: std::env::var("TERM").ok(),
    };
    exec::client(
        stream,
        &header,
        tokio::io::stdin(),
        tokio::io::stdout(),
        tokio::io::stderr(),
        Keepalive::default(),
    )
    .await
}

async fn open_exec(bs: &Babysit, peer: &str) -> Result<UnixStream> {
    let mut stream = connect_local(bs).await?;
    frame::write_line(&mut stream, &LocalRequest::Exec { peer: peer.into() }).await?;
    let line = frame::read_line(&mut stream)
        .await?
        .context("babysit serve closed the connection")?;
    let reply: ExecReply = serde_json::from_str(&line)?;
    if !reply.ok {
        bail!("{}", reply.error.unwrap_or_else(|| "dial failed".into()));
    }
    Ok(stream)
}

/// Ask the local serve for its status.
pub async fn status(bs: &Babysit) -> Result<Status> {
    let mut stream = connect_local(bs).await?;
    frame::write_line(&mut stream, &LocalRequest::Status).await?;
    let line = frame::read_line(&mut stream)
        .await?
        .context("babysit serve closed the connection")?;
    Ok(serde_json::from_str(&line)?)
}

pub fn print_status(status: &Status) {
    println!("node:      {}", status.node);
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
        println!("{}", serde_json::to_string(&status)?);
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
