#![cfg(all(unix, feature = "tailnet"))]
//! `--host ts://<name>` end to end through the real `__tailnet-exec` helper and
//! the real exec server, with the tailnet hop replaced by a fake local
//! `serve.sock` that relays straight into the exec server.

use babysit::tailnet::exec::{self, Keepalive};
use babysit::tailnet::{ExecReply, LocalRequest, frame};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex};
use tokio::net::UnixListener;
use tokio::process::Command;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_babysit"))
}

/// Short HOME so `~/.babysit-sockets/serve.sock` fits a socket path.
fn short_home(label: &str) -> PathBuf {
    let home = PathBuf::from(format!("/tmp/bt-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join(".babysit-sockets")).unwrap();
    home
}

/// A fake local serve: answers `exec` for `babysit-box` by running the real
/// exec server (with HOME = `home`) on the same connection. Records peers.
fn fake_serve(home: &Path) -> Arc<Mutex<Vec<String>>> {
    let socket = home.join(".babysit-sockets/serve.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_task = seen.clone();
    let task_home = home.to_path_buf();
    tokio::spawn(async move {
        let home = task_home;
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let seen = seen_task.clone();
            let home = home.clone();
            tokio::spawn(async move {
                let line = frame::read_line(&mut stream).await.unwrap().unwrap();
                let LocalRequest::Exec { peer } = serde_json::from_str(&line).unwrap() else {
                    panic!("unexpected request {line}");
                };
                seen.lock().unwrap().push(peer.clone());
                if peer != "babysit-box" {
                    let reply = ExecReply {
                        ok: false,
                        error: Some(format!("no tailnet node named {peer}")),
                    };
                    frame::write_line(&mut stream, &reply).await.unwrap();
                    return;
                }
                let reply = ExecReply {
                    ok: true,
                    error: None,
                };
                frame::write_line(&mut stream, &reply).await.unwrap();
                // The exec server runs the given program; a wrapper script
                // pins HOME for the "remote" babysit.
                let wrapper = home.join("remote-babysit");
                let _ = exec::serve(stream, &wrapper, Keepalive::default()).await;
            });
        }
    });
    let wrapper = home.join("remote-babysit");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nHOME='{}' exec '{}' \"$@\"\n",
            home.display(),
            bin().display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    seen
}

async fn cli(home: &Path, args: &[&str]) -> Output {
    Command::new(bin())
        .env("HOME", home)
        .env_remove("BABYSIT_NAMESPACE")
        .env_remove("BABYSIT_SESSION_ID")
        .args(args)
        .output()
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn ts_host_runs_status_and_kills_through_the_gateway() {
    let home = short_home("ts");
    let seen = fake_serve(&home);

    let run = cli(
        &home,
        &[
            "--host", "ts://box", "run", "--id", "tsjob", "--detach", "--", "sleep", "30",
        ],
    )
    .await;
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );

    let status = cli(
        &home,
        &["--host", "ts://box", "status", "-s", "tsjob", "--json"],
    )
    .await;
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let value: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(value["session"], "tsjob");
    assert_eq!(value["status"]["state"], "running");

    let missing = cli(&home, &["--host", "ts://box", "status", "-s", "nope"]).await;
    assert!(!missing.status.success());
    assert_ne!(
        missing.status.code(),
        Some(255),
        "a remote error is not a transport failure"
    );

    let kill = cli(&home, &["--host", "ts://box", "kill", "-s", "tsjob"]).await;
    assert!(
        kill.status.success(),
        "{}",
        String::from_utf8_lossy(&kill.stderr)
    );
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .all(|peer| peer == "babysit-box")
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test(flavor = "multi_thread")]
async fn foreground_ts_run_attaches_and_returns_the_exit_code() {
    let home = short_home("tsfg");
    fake_serve(&home);
    let run = cli(
        &home,
        &[
            "--host",
            "ts://box",
            "run",
            "--no-tty",
            "--",
            "sh",
            "-c",
            "sleep 1; echo from-remote; exit 3",
        ],
    )
    .await;
    assert_eq!(
        run.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(String::from_utf8_lossy(&run.stdout).contains("from-remote"));
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_peer_and_missing_serve_are_transport_failures() {
    let home = short_home("tsfail");
    let helper = cli(&home, &["__tailnet-exec", "box", "--", "list"]).await;
    assert_eq!(helper.status.code(), Some(255));
    assert!(String::from_utf8_lossy(&helper.stderr).contains("babysit serve is not running"));

    fake_serve(&home);
    let unknown = cli(&home, &["--host", "ts://other", "list"]).await;
    assert_eq!(unknown.status.code(), Some(255));
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("no tailnet node named babysit-other")
    );
    let _ = std::fs::remove_dir_all(&home);
}
