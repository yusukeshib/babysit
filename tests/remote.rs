#![cfg(all(unix, feature = "tailnet"))]
//! `--host` routing (remote run, attach and its reconnects, proxied
//! commands) against a fake local serve that relays to the real exec server
//! and can inject transport faults (see `common`).

mod common;

use common::{FakeServe, Fault, HOST, blocking};
use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::time::Duration;

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn started_id(output: &Output) -> String {
    assert!(output.status.success(), "{}", stderr(output));
    serde_json::from_slice::<Value>(&output.stdout).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_commands_run_on_the_tailnet_host() {
    let serve = FakeServe::start("rrun", Fault::None);
    blocking(move || {
        let id = started_id(&serve.cli(&[
            "--host",
            HOST,
            "run",
            "-d",
            "--json",
            "--",
            "sh",
            "-c",
            "printf remote-ok",
        ]));
        assert!(
            serve
                .cli(&["--host", HOST, "wait", "-s", &id])
                .status
                .success()
        );
        let log = serve.cli(&["--host", HOST, "log", "-s", &id]);
        assert_eq!(log.stdout, b"remote-ok");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn other_hosts_are_rejected_before_anything_is_sent() {
    let serve = FakeServe::start("rssh", Fault::None);
    blocking(move || {
        for host in ["user@fake", "ssh-alias"] {
            let output = serve.cli(&["--host", host, "list", "--json"]);
            assert!(!output.status.success());
            assert!(
                stderr(&output).contains("ts://<name>"),
                "{}",
                stderr(&output)
            );
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn put_forwards_stdin_to_the_remote_file() {
    let serve = FakeServe::start("rput", Fault::None);
    blocking(move || {
        let id =
            started_id(&serve.cli(&["--host", HOST, "run", "-d", "--json", "--", "sleep", "30"]));
        let bytes: Vec<u8> = (0..=255u8).collect();
        let mut child = serve
            .command()
            .args(["--host", HOST, "put", "-s", &id, "--", "up.bin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&bytes).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        let printed = String::from_utf8(output.stdout).unwrap();
        let path = PathBuf::from(printed.trim_end_matches('\n'));
        assert!(path.ends_with(format!(".babysit/uploads/{id}/up.bin")));
        assert_eq!(fs::read(&path).unwrap(), bytes);
        let _ = serve.cli(&["--host", HOST, "kill", "-s", &id]);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_run_forwards_the_title_and_title_command_is_proxied() {
    let serve = FakeServe::start("rtitle", Fault::None);
    blocking(move || {
        let list = || {
            let output = serve.cli(&["--host", HOST, "list", "--json"]);
            assert!(output.status.success(), "{}", stderr(&output));
            serde_json::from_slice::<Value>(&output.stdout).unwrap()[0].clone()
        };
        // Quotes, a leading `-` and a newline all arrive as they were.
        let started = serve.cli(&[
            "--host",
            HOST,
            "run",
            "-d",
            "--json",
            "--id",
            "rt",
            "--title",
            "-it's \"quoted\"\nnext",
            "--",
            "true",
        ]);
        assert!(started.status.success(), "{}", stderr(&started));
        assert_eq!(list()["title"], "-it's \"quoted\" next");

        let set = serve.cli(&[
            "--host",
            HOST,
            "title",
            "-s",
            "rt",
            "remote title",
            "--json",
        ]);
        assert!(set.status.success(), "{}", stderr(&set));
        assert_eq!(
            serde_json::from_slice::<Value>(&set.stdout).unwrap(),
            serde_json::json!({"id": "rt", "title": "remote title"})
        );
        assert_eq!(list()["title"], "remote title");

        let cleared = serve.cli(&["--host", HOST, "title", "-s", "rt", "--clear"]);
        assert!(cleared.status.success());
        assert!(list()["title"].is_null());

        // An empty title fails locally, before the remote is contacted.
        let empty = serve.cli(&[
            "--host", HOST, "run", "-d", "--id", "rt2", "--title", " ", "--", "true",
        ]);
        assert!(!empty.status.success());
        assert!(stderr(&empty).contains("title must not be empty"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn activity_command_is_proxied() {
    let serve = FakeServe::start("ractivity", Fault::None);
    blocking(move || {
        let id =
            started_id(&serve.cli(&["--host", HOST, "run", "-d", "--json", "--", "sleep", "30"]));
        let row = || {
            let output = serve.cli(&["--host", HOST, "list", "--json"]);
            assert!(output.status.success(), "{}", stderr(&output));
            serde_json::from_slice::<Value>(&output.stdout).unwrap()[0].clone()
        };
        let set = serve.cli(&["--host", HOST, "activity", "-s", &id, "busy", "--json"]);
        assert!(set.status.success(), "{}", stderr(&set));
        assert_eq!(
            serde_json::from_slice::<Value>(&set.stdout).unwrap(),
            serde_json::json!({"id": id, "activity": "busy"})
        );
        assert_eq!(row()["activity"], "busy");
        let cleared = serve.cli(&["--host", HOST, "activity", "-s", &id, "--clear"]);
        assert!(cleared.status.success(), "{}", stderr(&cleared));
        assert!(row().get("activity").is_none());
        let _ = serve.cli(&["--host", HOST, "kill", "-s", &id]);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn incompatible_remote_is_rejected_before_foreground_run_creation() {
    let serve = FakeServe::start("rold", Fault::Incompatible);
    blocking(move || {
        let output = serve.cli(&[
            "--host",
            HOST,
            "run",
            "--",
            "sh",
            "-c",
            "touch should-not-run",
        ]);
        assert!(!output.status.success());
        assert!(
            stderr(&output).contains("protocol 0 is incompatible"),
            "{}",
            stderr(&output)
        );
        assert!(!serve.home.join(".babysit/sessions").exists());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn standalone_escape_is_forwarded_without_waiting_for_another_key() {
    let serve = FakeServe::start("resc", Fault::None);
    blocking(move || {
        let id = started_id(&serve.cli(&[
            "--host",
            HOST,
            "run",
            "-d",
            "--json",
            "--no-tty",
            "--",
            "sh",
            "-c",
            "dd bs=1 count=1 2>/dev/null | od -An -tx1",
        ]));
        let mut child = serve
            .command()
            .args(["--host", HOST, "attach", "-s", &id])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        child.stdin.take().unwrap().write_all(&[0x1b]).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        assert!(String::from_utf8_lossy(&output.stdout).contains("1b"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ambiguous_creation_recovers_the_generated_id_without_spawning_twice() {
    let serve = FakeServe::start("rdrop", Fault::DropFirstRunExit);
    blocking(move || {
        let starts = serve.home.join("creation-starts");
        let script = format!("printf x >> '{}'; sleep .1", starts.display());
        let id = started_id(&serve.cli(&[
            "--host", HOST, "run", "-d", "--json", "--", "sh", "-c", &script,
        ]));
        let _ = serve.cli(&["--host", HOST, "wait", "-s", &id]);
        assert_eq!(fs::read(&starts).unwrap(), b"x");
        let sessions = serve.cli(&["--host", HOST, "list", "--json"]);
        let sessions: Value = serde_json::from_slice(&sessions.stdout).unwrap();
        assert_eq!(sessions.as_array().unwrap().len(), 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn foreground_run_reconnects_without_duplicate_output_or_process_restart() {
    let serve = FakeServe::start("rrecon", Fault::CutFirstBridgeAfterOutput);
    blocking(move || {
        let starts = serve.home.join("starts");
        let script = format!(
            "printf x >> '{}'; printf A; sleep .20; printf B; sleep .80; printf C; stty size",
            starts.display()
        );
        // `--tty`: `stty size` needs the PTY, and stdin here is not a terminal.
        let output = serve.cli(&["--host", HOST, "run", "--tty", "--", "sh", "-c", &script]);
        assert!(output.status.success(), "{}", stderr(&output));
        assert!(
            output.stdout.starts_with(b"ABC"),
            "{:?}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("24 80"));
        assert!(stderr(&output).contains("reconnecting"));
        let sessions = serve.cli(&["--host", HOST, "list", "--json"]);
        let sessions: Value = serde_json::from_slice(&sessions.stdout).unwrap();
        assert_eq!(sessions.as_array().unwrap().len(), 1);
        assert_eq!(
            fs::read(&starts).unwrap(),
            b"x",
            "wrapped command must run once"
        );
    })
    .await;
}

/// The detach hotkey is read from a terminal only, so this attach runs in a
/// PTY.
#[tokio::test(flavor = "multi_thread")]
async fn detach_sequence_works_while_waiting_to_reconnect() {
    use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
    use std::io::Read;
    use std::sync::{Arc, Mutex};
    let serve = FakeServe::start("rdet", Fault::CutFirstBridgeAfterOutput);
    blocking(move || {
        let id = started_id(&serve.cli(&[
            "--host",
            HOST,
            "run",
            "-d",
            "--json",
            "--",
            "sh",
            "-c",
            "printf A; sleep 2",
        ]));
        let pair = NativePtySystem::default()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut command = CommandBuilder::new(common::bin());
        command.args(["--host", HOST, "attach", "-s", &id]);
        command.env("HOME", &serve.home);
        command.env_remove("BABYSIT_SESSION_ID");
        command.env_remove("BABYSIT_NAMESPACE");
        let mut child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);
        let screen = Arc::new(Mutex::new(Vec::new()));
        let mut reader = pair.master.try_clone_reader().unwrap();
        {
            let screen = screen.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    screen.lock().unwrap().extend_from_slice(&buf[..n]);
                }
            });
        }
        let text = || String::from_utf8_lossy(&screen.lock().unwrap()).into_owned();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !text().contains("econnecting") {
            assert!(std::time::Instant::now() < deadline, "{}", text());
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut keys = pair.master.take_writer().unwrap();
        keys.write_all(&[0x1c, 0x1c]).unwrap();
        keys.flush().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            assert!(std::time::Instant::now() < deadline, "{}", text());
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(status.success(), "{}", text());
        let status = serve.cli(&["--host", HOST, "status", "-s", &id, "--json"]);
        let status: Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(
            status["status"]["state"], "running",
            "detach must not kill the session"
        );
        let _ = serve.cli(&["--host", HOST, "wait", "-s", &id]);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn transformed_view_fails_instead_of_replaying_duplicate_output() {
    let serve = FakeServe::start("rview", Fault::CutFirstBridgeAfterOutput);
    blocking(move || {
        let id = started_id(&serve.cli(&[
            "--host",
            HOST,
            "run",
            "-d",
            "--json",
            "--view-cmd",
            "cat",
            "--",
            "sh",
            "-c",
            "printf A; sleep 2; printf B",
        ]));
        let output = serve.cli(&["--host", HOST, "attach", "-s", &id]);
        assert!(!output.status.success());
        assert!(output.stdout.starts_with(b"A"));
        assert_eq!(
            output.stdout.iter().filter(|&&byte| byte == b'A').count(),
            1
        );
        assert!(
            stderr(&output).contains("reconnect is unavailable for --view-cmd"),
            "{}",
            stderr(&output)
        );
        let _ = serve.cli(&["--host", HOST, "kill", "-s", &id]);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn no_reconnect_returns_on_transport_loss_and_leaves_session_running() {
    let serve = FakeServe::start("rnore", Fault::CutFirstBridgeAfterOutput);
    blocking(move || {
        let id = started_id(&serve.cli(&[
            "--host",
            HOST,
            "run",
            "-d",
            "--json",
            "--",
            "sh",
            "-c",
            "printf A; sleep 1; printf B",
        ]));
        let attached = serve.cli(&["--host", HOST, "attach", "-s", &id, "--no-reconnect"]);
        assert!(!attached.status.success());
        assert!(!stderr(&attached).contains("reconnecting"));
        let status = serve.cli(&["--host", HOST, "status", "-s", &id, "--json"]);
        assert!(
            status.status.success(),
            "transport loss must not kill the worker"
        );
        let _ = serve.cli(&["--host", HOST, "wait", "-s", &id]);
    })
    .await;
}

/// Piped input handed to a connection that is then lost may or may not have
/// arrived: the attach fails instead of reconnecting, and the session keeps
/// running.
#[tokio::test(flavor = "multi_thread")]
async fn a_loss_after_piped_input_fails_instead_of_reconnecting() {
    let serve = FakeServe::start("rpipe", Fault::CutFirstBridgeAfterOutput);
    blocking(move || {
        let id = started_id(&serve.cli(&[
            "--host",
            HOST,
            "run",
            "-d",
            "--json",
            "--no-tty",
            "--",
            "sh",
            "-c",
            "read line; printf got-$line; sleep 3",
        ]));
        let mut child = serve
            .command()
            .args(["--host", HOST, "attach", "-s", &id, "--since", "0"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Kept open: the end of input is not what ends the attach.
        let mut input = child.stdin.take().unwrap();
        input.write_all(b"ping\n").unwrap();
        let output = child.wait_with_output().unwrap();
        drop(input);
        assert!(!output.status.success());
        assert!(output.stdout.starts_with(b"got-ping"), "{output:?}");
        assert!(
            stderr(&output).contains("how much of it arrived is unknown"),
            "{}",
            stderr(&output)
        );
        let status = serve.cli(&["--host", HOST, "status", "-s", &id, "--json"]);
        let status: Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(status["status"]["state"], "running");
        let _ = serve.cli(&["--host", HOST, "kill", "-s", &id]);
    })
    .await;
}

/// Remote `attach` names its session with `-s`: `$BABYSIT_SESSION_ID` is a
/// local session's id.
#[tokio::test(flavor = "multi_thread")]
async fn remote_attach_requires_a_session() {
    let serve = FakeServe::start("rattsid", Fault::None);
    blocking(move || {
        let output = serve
            .command()
            .env("BABYSIT_SESSION_ID", "local-session")
            .args(["--host", HOST, "attach"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            stderr(&output).contains("remote attach requires --session"),
            "{}",
            stderr(&output)
        );
    })
    .await;
}

/// `events` reads sync requests from stdin, so they are relayed.
#[tokio::test(flavor = "multi_thread")]
async fn events_forwards_sync_requests() {
    let serve = FakeServe::start("revt", Fault::None);
    blocking(move || {
        let mut child = serve
            .command()
            .args(["--host", HOST, "events", "--interval", "1h"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(b"{\"sync\":7}\n").unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut types = Vec::new();
        loop {
            let line = lines
                .next()
                .expect("events ended before answering the sync request")
                .unwrap();
            let event: Value = serde_json::from_str(&line).unwrap();
            types.push(event["type"].as_str().unwrap().to_owned());
            if event["type"] == "synced" {
                assert_eq!(event["sync"], 7);
                break;
            }
        }
        assert_eq!(types[..2], ["hello", "snapshot"]);
        // stdin EOF ends the stream.
        drop(input);
        assert!(child.wait().unwrap().success());
    })
    .await;
}

/// The remote `run` forwarding passes hyphen-leading values as values too.
#[tokio::test(flavor = "multi_thread")]
async fn remote_run_forwards_hyphen_leading_values() {
    let serve = FakeServe::start("rhyph", Fault::None);
    blocking(move || {
        let started = serve
            .command()
            .env("BABYSIT_SESSION_ID", "-d")
            .args([
                "--host",
                HOST,
                "run",
                "-d",
                "--json",
                "--id=-d",
                "--namespace=--no-tty",
                "--view-cmd=-d",
                "--",
                "true",
            ])
            .output()
            .unwrap();
        assert!(started.status.success(), "{}", stderr(&started));
        let meta = serve.home.join(".babysit/sessions/-d/meta.json");
        let meta: Value = serde_json::from_slice(&fs::read(meta).unwrap()).unwrap();
        assert_eq!(meta["namespace"], "--no-tty");
        assert_eq!(meta["parent"], "-d");
    })
    .await;
}
