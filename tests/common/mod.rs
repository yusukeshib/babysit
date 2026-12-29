//! A fake local `babysit serve` for `--host ts://box` tests: it answers
//! `exec` for `babysit-box` by relaying the exec protocol to the real exec
//! server, which runs the real babysit with HOME pinned to the test's home.
//! The relay can inject transport faults (see [`Fault`]).
#![allow(dead_code)]

use babysit::attach::{S_OUTPUT, S_OUTPUT_OFFSET};
use babysit::tailnet::exec::{self, Keepalive};
use babysit::tailnet::frame::{self, EXIT, ExecHeader, Frame, STDOUT};
use babysit::tailnet::{ExecReply, LocalRequest};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::net::{UnixListener, UnixStream};

/// The remote host every test talks to.
pub const HOST: &str = "ts://box";

pub fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_babysit")
}

/// What the fake serve does to the connections it relays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Relay faithfully.
    None,
    /// Answer every call as a babysit that speaks protocol 0, running
    /// nothing.
    Incompatible,
    /// Run the first `run`, then drop the connection instead of its exit
    /// code (the outcome is unknown to the client).
    DropFirstRunExit,
    /// Cut the first `__remote-bridge` connection right after its first
    /// output frame; later ones work.
    CutFirstBridgeAfterOutput,
}

pub struct FakeServe {
    /// HOME of both the local and the "remote" babysit.
    pub home: PathBuf,
}

impl FakeServe {
    /// Start serving on `<home>/.babysit-sockets/serve.sock`. Needs a tokio
    /// runtime; the home is short so the socket path fits.
    pub fn start(label: &str, fault: Fault) -> Self {
        let home = PathBuf::from(format!("/tmp/bt-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".babysit-sockets")).unwrap();
        let wrapper = home.join("remote-babysit");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nHOME='{}' exec '{}' \"$@\"\n",
                home.display(),
                bin()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let listener = UnixListener::bind(home.join(".babysit-sockets/serve.sock")).unwrap();
        let once = Arc::new(AtomicBool::new(false));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(handle(stream, wrapper.clone(), fault, once.clone()));
            }
        });
        Self { home }
    }

    /// The babysit CLI with this home.
    pub fn command(&self) -> Command {
        let mut command = Command::new(bin());
        command
            .env("HOME", &self.home)
            .env_remove("BABYSIT_NAMESPACE")
            .env_remove("BABYSIT_SESSION_ID");
        command
    }

    pub fn cli(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }
}

impl Drop for FakeServe {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// Run blocking test code (which runs the CLI and waits for it) off the
/// runtime that serves it.
pub async fn blocking(test: impl FnOnce() + Send + 'static) {
    if let Err(error) = tokio::task::spawn_blocking(test).await {
        std::panic::resume_unwind(error.into_panic());
    }
}

enum Cut {
    Exit,
    AfterOutput,
}

async fn handle(mut stream: UnixStream, wrapper: PathBuf, fault: Fault, once: Arc<AtomicBool>) {
    let Ok(Some(line)) = frame::read_line(&mut stream).await else {
        return;
    };
    let Ok(LocalRequest::Exec { peer, .. }) = serde_json::from_str(&line) else {
        return;
    };
    if peer != "babysit-box" {
        let reply = ExecReply {
            ok: false,
            error: Some(format!("no tailnet node named {peer}")),
            queued: false,
        };
        let _ = frame::write_line(&mut stream, &reply).await;
        return;
    }
    let reply = ExecReply {
        ok: true,
        error: None,
        queued: false,
    };
    if frame::write_line(&mut stream, &reply).await.is_err() {
        return;
    }
    let Ok(Some(line)) = frame::read_line(&mut stream).await else {
        return;
    };
    let mut header: ExecHeader = serde_json::from_str(&line).unwrap();
    // Plain output frames, so that the cuts below can see attach frames.
    header.compress.clear();
    let (mut client_rd, mut client_wr) = stream.into_split();
    if fault == Fault::Incompatible {
        let info = b"{\"protocol\":0,\"version\":\"old\"}\n".to_vec();
        let _ = frame::write_frame(&mut client_wr, &Frame::new(STDOUT, info)).await;
        let _ = frame::write_frame(&mut client_wr, &Frame::exit(0)).await;
        return;
    }
    let first = |command: &str| {
        header.args.first().map(String::as_str) == Some(command)
            && !once.swap(true, Ordering::SeqCst)
    };
    let cut = match fault {
        Fault::DropFirstRunExit if first("run") => Some(Cut::Exit),
        Fault::CutFirstBridgeAfterOutput if first("__remote-bridge") => Some(Cut::AfterOutput),
        _ => None,
    };

    let (server, relay) = tokio::io::duplex(1 << 16);
    tokio::spawn(async move {
        let _ = exec::serve(server, &wrapper, Keepalive::default()).await;
    });
    let (mut relay_rd, mut relay_wr) = tokio::io::split(relay);
    if frame::write_line(&mut relay_wr, &header).await.is_err() {
        return;
    }
    let up = async move {
        while let Ok(Some(frame)) = frame::read_frame(&mut client_rd).await {
            if frame::write_frame(&mut relay_wr, &frame).await.is_err() {
                return;
            }
        }
    };
    let down = async move {
        let mut attach = AttachFrames::default();
        while let Ok(Some(frame)) = frame::read_frame(&mut relay_rd).await {
            match cut {
                Some(Cut::Exit) if frame.kind == EXIT => return,
                Some(Cut::AfterOutput) if frame.kind == STDOUT => {
                    if let Some(end) = attach.output_end(&frame.payload) {
                        let head = Frame::new(STDOUT, frame.payload[..end].to_vec());
                        let _ = frame::write_frame(&mut client_wr, &head).await;
                        return;
                    }
                }
                _ => {}
            }
            if frame::write_frame(&mut client_wr, &frame).await.is_err() {
                return;
            }
        }
    };
    // Either side ending ends both: the client sees a lost connection, and
    // the exec server hangs up the remote command.
    tokio::select! {
        _ = up => {}
        _ = down => {}
    }
}

/// Splits a bridge's stdout into attach frames.
#[derive(Default)]
struct AttachFrames {
    pending: Vec<u8>,
}

impl AttachFrames {
    /// Feeds `payload`; returns where in it the first output frame ends.
    fn output_end(&mut self, payload: &[u8]) -> Option<usize> {
        let before = self.pending.len();
        self.pending.extend_from_slice(payload);
        let mut at = 0;
        while self.pending.len() >= at + 5 {
            let len = u32::from_be_bytes(self.pending[at + 1..at + 5].try_into().unwrap()) as usize;
            if self.pending.len() < at + 5 + len {
                break;
            }
            let kind = self.pending[at];
            at += 5 + len;
            if kind == S_OUTPUT || kind == S_OUTPUT_OFFSET {
                return Some(at - before);
            }
        }
        self.pending.drain(..at);
        None
    }
}
