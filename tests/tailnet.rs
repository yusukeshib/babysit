#![cfg(all(unix, feature = "tailnet"))]
//! `--host ts://<name>` end to end through the in-process exec client and
//! the real exec server, with the tailnet hop replaced by a fake local
//! `serve.sock` that relays straight into the exec server.

use babysit::tailnet::exec::{self, Keepalive};
use babysit::tailnet::{ExecReply, Host, LocalRequest, frame};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicUsize, Ordering};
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

/// Bulk connections the fake serves were asked for; only the `cat` test
/// makes any.
static BULK_CALLS: AtomicUsize = AtomicUsize::new(0);

/// A fake local serve: answers `exec` for `babysit-box` by running the real
/// exec server (with HOME = `home`) on the same connection. Records peers.
fn fake_serve(home: &Path) -> Arc<Mutex<Vec<String>>> {
    fake_serve_to(home, home)
}

/// [`fake_serve`] in `home`, whose ts://box runs babysit with HOME =
/// `remote`: a second host with its own registry when the two differ.
fn fake_serve_to(home: &Path, remote: &Path) -> Arc<Mutex<Vec<String>>> {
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
                let peer = match serde_json::from_str(&line).unwrap() {
                    // Refused as by a serve of another version: the client scans itself.
                    LocalRequest::Events(_) => {
                        let reply = ExecReply {
                            ok: false,
                            error: None,
                            queued: false,
                        };
                        frame::write_line(&mut stream, &reply).await.unwrap();
                        return;
                    }
                    LocalRequest::Exec { peer, bulk } => {
                        if bulk {
                            // As serve does while all turns are taken.
                            let queued = ExecReply {
                                queued: true,
                                ..Default::default()
                            };
                            frame::write_line(&mut stream, &queued).await.unwrap();
                            BULK_CALLS.fetch_add(1, Ordering::SeqCst);
                        }
                        peer
                    }
                    LocalRequest::Hosts => {
                        let hosts: Result<Vec<Host>, String> = Ok(vec![
                            Host {
                                name: "box".into(),
                                node: "babysit-box".into(),
                                ipv4: "100.64.0.2".into(),
                                online: Some(true),
                            },
                            Host {
                                name: "gone".into(),
                                node: "babysit-gone".into(),
                                ipv4: "100.64.0.3".into(),
                                online: Some(false),
                            },
                        ]);
                        frame::write_line(&mut stream, &hosts).await.unwrap();
                        return;
                    }
                    LocalRequest::Status => {
                        let status = babysit::tailnet::Status {
                            node: "babysit-here".into(),
                            version: env!("CARGO_PKG_VERSION").into(),
                            auth: "authorized".into(),
                            login_url: None,
                            ipv4: Some("100.64.0.1".into()),
                            listening: true,
                        };
                        frame::write_line(&mut stream, &status).await.unwrap();
                        return;
                    }
                };
                seen.lock().unwrap().push(peer.clone());
                if peer != "babysit-box" {
                    let reply = ExecReply {
                        ok: false,
                        error: Some(format!("no tailnet node named {peer}")),
                        queued: false,
                    };
                    frame::write_line(&mut stream, &reply).await.unwrap();
                    return;
                }
                let reply = ExecReply {
                    ok: true,
                    error: None,
                    queued: false,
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
            remote.display(),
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

/// A caller with every signal blocked (as GUI executor threads have) must
/// not make a ts:// call hang.
#[tokio::test(flavor = "multi_thread")]
async fn ts_call_finishes_when_started_with_signals_blocked() {
    let home = short_home("mask");
    let _seen = fake_serve(&home);
    let mut cmd = Command::new(bin());
    cmd.env("HOME", &home)
        .env_remove("BABYSIT_NAMESPACE")
        .env_remove("BABYSIT_SESSION_ID")
        .args(["--host", "ts://box", "list", "--json"])
        .kill_on_drop(true);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            nix::sys::signal::SigSet::all()
                .thread_set_mask()
                .map_err(std::io::Error::from)
        });
    }
    let out = tokio::time::timeout(std::time::Duration::from_secs(15), cmd.output())
        .await
        .expect("babysit hung with an inherited blocked signal mask")
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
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
async fn ts_run_forwards_the_title_and_title_command_is_relayed() {
    let home = short_home("tstitle");
    fake_serve(&home);
    let run = cli(
        &home,
        &[
            "--host",
            "ts://box",
            "run",
            "--id",
            "tstitled",
            "--detach",
            "--title",
            "-ts\ttitle",
            "--",
            "true",
        ],
    )
    .await;
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let title = |home: PathBuf| async move {
        let list = cli(&home, &["--host", "ts://box", "list", "--json"]).await;
        assert!(
            list.status.success(),
            "{}",
            String::from_utf8_lossy(&list.stderr)
        );
        let rows: Value = serde_json::from_slice(&list.stdout).unwrap();
        rows[0]["title"].clone()
    };
    assert_eq!(title(home.clone()).await, "-ts title");

    let set = cli(
        &home,
        &["--host", "ts://box", "title", "-s", "tstitled", "renamed"],
    )
    .await;
    assert!(
        set.status.success(),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );
    assert_eq!(title(home.clone()).await, "renamed");
    let _ = std::fs::remove_dir_all(&home);
}

/// `send --key` works over ts:// like locally: a repeat of the key is
/// reported as a duplicate and writes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn ts_send_with_a_repeated_key_writes_once() {
    let home = short_home("tskey");
    fake_serve(&home);
    let run = cli(
        &home,
        &[
            "--host", "ts://box", "run", "--id", "tskeyed", "--detach", "--no-tty", "--", "cat",
        ],
    )
    .await;
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let send = |home: PathBuf| async move {
        let args = [
            "--host", "ts://box", "send", "-s", "tskeyed", "--key", "k", "--json", "hi",
        ];
        let out = cli(&home, &args).await;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let first = send(home.clone()).await;
    let again = send(home.clone()).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let log = std::fs::read(home.join(".babysit/sessions/tskeyed/output.log")).unwrap();
    let _ = cli(&home, &["--host", "ts://box", "kill", "-s", "tskeyed"]).await;
    let _ = std::fs::remove_dir_all(&home);
    assert_eq!(first["duplicate"], false, "{first}");
    assert_eq!(again["duplicate"], true, "{again}");
    assert_eq!(again["offset"], first["offset"]);
    assert_eq!(String::from_utf8_lossy(&log), "hi\n");
}

/// `send --eof` closes a `--no-tty` session's stdin, locally and through a
/// remote host: `cat` reads end-of-file and exits 0.
#[tokio::test(flavor = "multi_thread")]
async fn send_eof_ends_a_pipe_session_locally_and_remotely() {
    let home = short_home("tssendeof");
    fake_serve(&home);
    for (id, host) in [("localeof", "local"), ("remoteeof", "ts://box")] {
        let run = cli(
            &home,
            &[
                "--host", host, "run", "--id", id, "--detach", "--no-tty", "--", "cat",
            ],
        )
        .await;
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        let sent = cli(&home, &["--host", host, "send", "-s", id, "hi"]).await;
        assert!(sent.status.success());
        let eof = cli(
            &home,
            &["--host", host, "send", "-s", id, "--eof", "--json"],
        )
        .await;
        assert!(
            eof.status.success(),
            "{}",
            String::from_utf8_lossy(&eof.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&eof.stdout).unwrap(),
            serde_json::json!({"eof": true})
        );
        let wait = cli(
            &home,
            &["--host", host, "wait", "-s", id, "--timeout", "10s"],
        )
        .await;
        assert_eq!(
            wait.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&wait.stderr)
        );
        let status = cli(&home, &["--host", host, "status", "-s", id, "--json"]).await;
        let status: Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(status["status"]["exit_code"], 0, "{status}");
        let log = std::fs::read(home.join(format!(".babysit/sessions/{id}/output.log"))).unwrap();
        assert_eq!(String::from_utf8_lossy(&log), "hi\n");
    }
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
async fn hosts_are_probed_and_list_all_hosts_merges_them() {
    let home = short_home("tshosts");
    fake_serve(&home);
    let hosts = cli(&home, &["hosts", "--json"]).await;
    assert!(
        hosts.status.success(),
        "{}",
        String::from_utf8_lossy(&hosts.stderr)
    );
    let rows: Value = serde_json::from_slice(&hosts.stdout).unwrap();
    assert_eq!(rows[0]["host"], "ts://box");
    assert_eq!(rows[0]["reachable"], true);
    assert_eq!(rows[0]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(rows[1]["name"], "gone");
    assert_eq!(rows[1]["reachable"], false);

    // "box" is served from the same HOME, so its session shows up twice:
    // once locally and once through ts://box.
    let run = cli(
        &home,
        &["run", "--id", "alljob", "--detach", "--", "sleep", "30"],
    )
    .await;
    assert!(run.status.success());
    let list = cli(&home, &["list", "--all-hosts", "--json"]).await;
    assert!(
        !list.status.success(),
        "the offline host makes the listing incomplete"
    );
    let rows: Value = serde_json::from_slice(&list.stdout).unwrap();
    let hosts: Vec<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["id"] == "alljob")
        .map(|row| row["host"].as_str().unwrap())
        .collect();
    assert_eq!(hosts, ["local", "ts://box"]);
    assert!(String::from_utf8_lossy(&list.stderr).contains("ts://gone"));
    let _ = cli(&home, &["kill", "-s", "alljob"]).await;
    let _ = std::fs::remove_dir_all(&home);
}

/// `host-label` and `host-description` set what `hosts` reports, also
/// through `--host`; `--usage` adds each host's snapshot and `--include-self`
/// this machine.
#[tokio::test(flavor = "multi_thread")]
async fn hosts_report_descriptions_and_usage() {
    let home = short_home("tsdesc");
    fake_serve(&home);
    let ok = |out: &Output| {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    let rows: Value =
        serde_json::from_slice(&cli(&home, &["hosts", "--json"]).await.stdout).unwrap();
    assert_eq!(rows[0]["label"], Value::Null);
    assert_eq!(rows[0]["description"], Value::Null);
    assert!(rows[0].get("usage").is_none(), "{rows}");

    // Set through the gateway (ts://box shares this HOME), read back locally.
    ok(&cli(
        &home,
        &["--host", "ts://box", "host-description", " T4 GPU box "],
    )
    .await);
    ok(&cli(&home, &["--host", "ts://box", "host-label", "Box"]).await);
    let shown = cli(&home, &["host-description"]).await;
    ok(&shown);
    assert_eq!(String::from_utf8_lossy(&shown.stdout), "T4 GPU box\n");

    let out = cli(&home, &["hosts", "--json", "--usage", "--include-self"]).await;
    ok(&out);
    let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
    let this = &rows[0];
    assert_eq!(this["self"], true);
    assert_eq!(this["host"], "ts://here");
    assert_eq!(this["label"], "Box");
    assert_eq!(this["description"], "T4 GPU box");
    assert!(
        this["usage"]["cpu"]["count"].as_u64().unwrap() > 0,
        "{this}"
    );
    let boxed = &rows[1];
    assert_eq!(boxed["host"], "ts://box");
    assert_eq!(boxed["self"], false);
    assert_eq!(boxed["label"], "Box");
    assert_eq!(boxed["description"], "T4 GPU box");
    assert!(
        boxed["usage"]["memory"]["total_bytes"].as_u64().unwrap() > 0,
        "{boxed}"
    );
    assert_eq!(boxed["usage_error"], Value::Null);
    let gone = &rows[2];
    assert_eq!(gone["usage"], Value::Null);
    assert_eq!(gone["usage_error"], "not reachable");

    let table = cli(&home, &["hosts", "--usage"]).await;
    ok(&table);
    let table = String::from_utf8_lossy(&table.stdout);
    let lines: Vec<&str> = table.lines().collect();
    assert!(lines[0].ends_with("DESCRIPTION"), "{table}");
    assert!(lines[0].contains(" LABEL "), "{table}");
    assert!(
        lines[1].starts_with("ts://box")
            && lines[1].contains(" Box ")
            && lines[1].ends_with("T4 GPU box"),
        "{table}"
    );
    assert!(
        lines[2].starts_with("    ") && lines[2].contains(" · cpu "),
        "{table}"
    );
    assert!(lines[3].starts_with("ts://gone"), "{table}");

    ok(&cli(&home, &["host-description", "--clear"]).await);
    let rows: Value =
        serde_json::from_slice(&cli(&home, &["hosts", "--json"]).await.stdout).unwrap();
    assert_eq!(rows[0]["description"], Value::Null);
    let _ = std::fs::remove_dir_all(&home);
}

/// `tailnet status --json` names this machine's `ts://` host only while the
/// node listens.
#[tokio::test(flavor = "multi_thread")]
async fn tailnet_status_reports_the_self_host_once_listening() {
    use babysit::tailnet::Status;
    for listening in [true, false] {
        let home = short_home(if listening { "tsself" } else { "tsselfno" });
        let listener = UnixListener::bind(home.join(".babysit-sockets/serve.sock")).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let line = frame::read_line(&mut stream).await.unwrap().unwrap();
            assert!(matches!(
                serde_json::from_str(&line).unwrap(),
                LocalRequest::Status
            ));
            let status = Status {
                node: "babysit-yusuke-t4".into(),
                version: "0.24.1".into(),
                auth: if listening {
                    "authorized"
                } else {
                    "needs_login"
                }
                .into(),
                login_url: None,
                ipv4: listening.then(|| "100.64.0.9".into()),
                listening,
            };
            frame::write_line(&mut stream, &status).await.unwrap();
        });
        let out = cli(&home, &["tailnet", "status", "--json"]).await;
        server.await.unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let value: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(value["node"], "babysit-yusuke-t4");
        if listening {
            assert_eq!(value["host"], "ts://yusuke-t4");
        } else {
            assert!(value.get("host").is_none(), "{value}");
        }
        let _ = std::fs::remove_dir_all(&home);
    }
}

async fn cli_stdin(home: &Path, args: &[&str], stdin: &'static [u8]) -> Output {
    use tokio::io::AsyncWriteExt;
    let mut child = Command::new(bin())
        .env("HOME", home)
        .env_remove("BABYSIT_NAMESPACE")
        .env_remove("BABYSIT_SESSION_ID")
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(stdin).await.unwrap();
    // Keep stdin open (attach ignores EOF anyway); the session's exit ends it.
    let output = tokio::time::timeout(std::time::Duration::from_secs(20), child.wait_with_output())
        .await
        .expect("attach did not finish")
        .unwrap();
    drop(input);
    output
}

/// A foreground `run` whose piped stdin ends ends the command's input, so
/// `babysit run -- sh -s < script` finishes, locally and over ts://, with
/// `--tty`, `--no-tty` and neither (pipes, as stdin is piped: the script is
/// not echoed). The last line has no newline: it still runs.
#[tokio::test(flavor = "multi_thread")]
async fn run_ends_the_command_input_at_stdin_eof() {
    use tokio::io::AsyncWriteExt;
    let home = short_home("tseof");
    fake_serve(&home);
    for host in [None, Some("ts://box")] {
        for tty in [Some("--tty"), Some("--no-tty"), None] {
            let mut args = Vec::new();
            if let Some(host) = host {
                args.extend(["--host", host]);
            }
            args.extend(["run", "--timeout", "30s"]);
            args.extend(tty);
            args.extend(["--", "sh", "-s"]);
            let mut child = Command::new(bin())
                .env("HOME", &home)
                .env_remove("BABYSIT_NAMESPACE")
                .env_remove("BABYSIT_SESSION_ID")
                .args(&args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut input = child.stdin.take().unwrap();
            input.write_all(b"echo sum-$((1+2))\nexit 7").await.unwrap();
            drop(input);
            let output =
                tokio::time::timeout(std::time::Duration::from_secs(20), child.wait_with_output())
                    .await
                    .unwrap_or_else(|_| panic!("{host:?} tty={tty:?}: run did not end"))
                    .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains("sum-3"),
                "{host:?} tty={tty:?}: {stdout:?} {}",
                String::from_utf8_lossy(&output.stderr)
            );
            if tty.is_none() {
                assert!(!stdout.contains("exit 7"), "echoed: {stdout:?}");
            }
            assert_eq!(
                output.status.code(),
                Some(7),
                "{host:?} tty={tty:?}: {stdout:?} {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
    let _ = std::fs::remove_dir_all(&home);
}

/// `attach --from-now` and `--since` skip the backlog, locally and over ts://,
/// so a line protocol can be driven through attach.
#[tokio::test(flavor = "multi_thread")]
async fn attach_since_skips_output_before_the_offset() {
    let home = short_home("tssince");
    fake_serve(&home);
    for (n, host) in [None, Some("ts://box")].into_iter().enumerate() {
        let id = format!("since{n}");
        let run = cli(
            &home,
            &[
                "run",
                "--id",
                &id,
                "--detach",
                "--no-tty",
                "--",
                "sh",
                "-c",
                "echo before; read l; echo got:$l; read m; echo second:$m",
            ],
        )
        .await;
        assert!(run.status.success());
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        // The first reply comes via `send`; the --since attach starts right
        // after it, so only the second reply may appear.
        let status = cli(&home, &["status", "-s", &id, "--json"]).await;
        let before: Value = serde_json::from_slice(&status.stdout).unwrap();
        let before = before["status"]["output_bytes"].as_u64().unwrap();
        assert_eq!(before, "before\n".len() as u64);

        let send = cli(&home, &["send", "-s", &id, "one"]).await;
        assert!(send.status.success());
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let since = (before + "got:one\n".len() as u64).to_string();
        let mut since_args = Vec::new();
        if let Some(host) = host {
            since_args.extend(["--host", host]);
        }
        since_args.extend(["attach", "-s", &id, "--since", &since]);
        let attach = cli_stdin(&home, &since_args, b"two\n").await;
        assert_eq!(
            String::from_utf8_lossy(&attach.stdout),
            "second:two\n",
            "{host:?}: {}",
            String::from_utf8_lossy(&attach.stderr)
        );
        assert!(attach.status.success());
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test(flavor = "multi_thread")]
async fn from_now_attach_streams_only_new_output() {
    let home = short_home("tsnow");
    fake_serve(&home);
    for (n, host) in [None, Some("ts://box")].into_iter().enumerate() {
        let id = format!("now{n}");
        let run = cli(
            &home,
            &[
                "run",
                "--id",
                &id,
                "--detach",
                "--no-tty",
                "--",
                "sh",
                "-c",
                "echo before; read l; echo got:$l",
            ],
        )
        .await;
        assert!(run.status.success());
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let mut args = Vec::new();
        if let Some(host) = host {
            args.extend(["--host", host]);
        }
        args.extend(["attach", "-s", &id, "--from-now"]);
        let attach = cli_stdin(&home, &args, b"hi\n").await;
        assert_eq!(
            String::from_utf8_lossy(&attach.stdout),
            "got:hi\n",
            "{host:?}: {}",
            String::from_utf8_lossy(&attach.stderr)
        );
        assert!(attach.status.success());
    }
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

/// A command that never reads stdin gets none over ts://: babysit does not
/// read the caller's stdin (a terminal in a background process group would
/// stop it with SIGTTIN) and the remote command sees EOF at once.
#[tokio::test(flavor = "multi_thread")]
async fn ts_commands_that_ignore_stdin_do_not_forward_it() {
    use std::io::{Seek, Write};
    use tokio::io::AsyncWriteExt;
    let home = short_home("tsnoin");
    let _seen = fake_serve(&home);
    // This "remote" babysit first reads its whole stdin, so it finishes only
    // once the transport closes the remote stdin.
    let remote_stdin = home.join("remote-stdin");
    std::fs::write(
        home.join("remote-babysit"),
        format!(
            "#!/bin/sh\ncat >> '{}'\nHOME='{}' exec '{}' \"$@\" </dev/null\n",
            remote_stdin.display(),
            home.display(),
            bin().display()
        ),
    )
    .unwrap();
    let command = || {
        let mut command = Command::new(bin());
        command
            .env("HOME", &home)
            .env_remove("BABYSIT_NAMESPACE")
            .env_remove("BABYSIT_SESSION_ID")
            .args(["--host", "ts://box", "list", "--json"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        command
    };
    let check = |output: &Output| {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            serde_json::json!([])
        );
    };

    // A caller stdin that is written to but never closed.
    let mut child = command()
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"must not be forwarded\n").await.unwrap();
    let output = tokio::time::timeout(std::time::Duration::from_secs(15), child.wait_with_output())
        .await
        .expect("`list` over ts:// waited for stdin")
        .unwrap();
    drop(input);
    check(&output);

    // A caller stdin that is a file: its shared offset shows nothing read it.
    let path = home.join("caller-stdin");
    let mut file = std::fs::File::create(&path).unwrap();
    file.write_all(b"must not be forwarded\n").unwrap();
    let mut file = std::fs::File::open(&path).unwrap();
    let output = command()
        .stdin(file.try_clone().unwrap())
        .output()
        .await
        .unwrap();
    check(&output);
    assert_eq!(file.stream_position().unwrap(), 0, "caller stdin was read");
    assert_eq!(std::fs::read(&remote_stdin).unwrap(), b"");
    let _ = std::fs::remove_dir_all(&home);
}

/// `events` reads sync requests from stdin, so ts:// still relays it.
#[tokio::test(flavor = "multi_thread")]
async fn ts_events_still_forwards_sync_requests() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let home = short_home("tsev");
    let _seen = fake_serve(&home);
    let mut child = Command::new(bin())
        .env("HOME", &home)
        .env_remove("BABYSIT_NAMESPACE")
        .env_remove("BABYSIT_SESSION_ID")
        .args(["--host", "ts://box", "events", "--interval", "1h"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"{\"sync\":7}\n").await.unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut types = Vec::new();
    let answered = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            let event: Value = serde_json::from_str(&line).unwrap();
            types.push(event["type"].as_str().unwrap().to_owned());
            if event["type"] == "synced" {
                return event["sync"].as_u64();
            }
        }
        None
    })
    .await
    .expect("events did not answer the sync request");
    assert_eq!(answered, Some(7), "events: {types:?}");
    assert_eq!(types[..2], ["hello", "snapshot"]);
    // stdin EOF ends the stream.
    drop(input);
    let status = tokio::time::timeout(std::time::Duration::from_secs(15), child.wait())
        .await
        .expect("events did not end at stdin EOF")
        .unwrap();
    assert!(status.success());
    let _ = std::fs::remove_dir_all(&home);
}

/// A ts:// run started from inside a session records it as its parent on
/// the remote host: the inherited `$BABYSIT_SESSION_ID` is forwarded, as the
/// namespace is.
#[tokio::test(flavor = "multi_thread")]
async fn ts_run_forwards_the_parent() {
    let home = short_home("tsparent");
    fake_serve(&home);
    let run = Command::new(bin())
        .env("HOME", &home)
        .env_remove("BABYSIT_NAMESPACE")
        .env("BABYSIT_SESSION_ID", "caller0parent")
        .args([
            "--host", "ts://box", "run", "--id", "tschild", "--detach", "--", "sleep", "30",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let list = cli(&home, &["--host", "ts://box", "list", "--json"]).await;
    let rows: Value = serde_json::from_slice(&list.stdout).unwrap();
    let child = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "tschild")
        .expect("the child is listed");
    assert_eq!(child["parent"], "caller0parent");
    cli(&home, &["--host", "ts://box", "kill", "-s", "tschild"]).await;
    let _ = std::fs::remove_dir_all(&home);
}

/// `--no-parent` on a ts:// run forwards no parent, and no new flag either,
/// so the remote session records none with any remote babysit.
#[tokio::test(flavor = "multi_thread")]
async fn ts_run_with_no_parent_forwards_no_parent() {
    let home = short_home("tsnoparent");
    fake_serve(&home);
    // The "remote" babysit records the arguments it is started with.
    let args_file = home.join("remote-args");
    let wrapper = home.join("remote-babysit");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nHOME='{}' exec '{}' \"$@\"\n",
            args_file.display(),
            home.display(),
            bin().display()
        ),
    )
    .unwrap();
    let run = Command::new(bin())
        .env("HOME", &home)
        .env_remove("BABYSIT_NAMESPACE")
        .env("BABYSIT_SESSION_ID", "caller0parent")
        .args([
            "--host",
            "ts://box",
            "run",
            "--no-parent",
            "--id",
            "tsnoparent",
            "--detach",
            "--",
            "sleep",
            "30",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let forwarded = std::fs::read_to_string(&args_file).unwrap();
    assert!(
        forwarded.lines().any(|a| a == "--id=tsnoparent"),
        "{forwarded}"
    );
    assert!(
        !forwarded
            .lines()
            .any(|a| a.starts_with("--parent") || a.starts_with("--no-parent")),
        "{forwarded}"
    );
    let list = cli(&home, &["--host", "ts://box", "list", "--json"]).await;
    let rows: Value = serde_json::from_slice(&list.stdout).unwrap();
    let child = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "tsnoparent")
        .expect("the session started");
    assert_eq!(child["parent"], Value::Null);
    cli(&home, &["--host", "ts://box", "kill", "-s", "tsnoparent"]).await;
    let _ = std::fs::remove_dir_all(&home);
}

/// A remote babysit older than `--parent` still starts the session, without
/// a parent: the flag is dropped when that babysit rejects it.
#[tokio::test(flavor = "multi_thread")]
async fn ts_run_without_parent_support_on_the_remote_still_starts() {
    let home = short_home("tsoldparent");
    fake_serve(&home);
    // The "remote" babysit rejects --parent as clap does for an unknown flag.
    let wrapper = home.join("remote-babysit");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do case \"$a\" in --parent|--parent=*) echo \"error: unexpected argument '--parent' found\" >&2; exit 2;; esac; done\nHOME='{}' exec '{}' \"$@\"\n",
            home.display(),
            bin().display()
        ),
    )
    .unwrap();
    let run = Command::new(bin())
        .env("HOME", &home)
        .env_remove("BABYSIT_NAMESPACE")
        .env("BABYSIT_SESSION_ID", "caller0parent")
        .args([
            "--host", "ts://box", "run", "--id", "tsold", "--detach", "--", "sleep", "30",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let list = cli(&home, &["--host", "ts://box", "list", "--json"]).await;
    let rows: Value = serde_json::from_slice(&list.stdout).unwrap();
    let child = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "tsold")
        .expect("the session started");
    assert_eq!(child["parent"], Value::Null);
    cli(&home, &["--host", "ts://box", "kill", "-s", "tsold"]).await;
    let _ = std::fs::remove_dir_all(&home);
}

/// Two hosts for `babysit parent`: this one (`home`) and ts://box, a babysit
/// with its own registry (`remote`). The fake hosts list also has ts://gone,
/// which is offline.
struct TwoHosts {
    home: PathBuf,
    remote: PathBuf,
}

impl TwoHosts {
    fn new(label: &str) -> Self {
        let home = short_home(label);
        let remote = short_home(&format!("{label}r"));
        fake_serve_to(&home, &remote);
        Self { home, remote }
    }

    /// Start `sh -c script` as `id` on `host` (`local` or `ts://box`), from
    /// inside `parent` (`$BABYSIT_SESSION_ID`), detached.
    async fn start(&self, host: &str, id: &str, parent: Option<&str>, script: &str) {
        let mut command = Command::new(bin());
        command
            .env("HOME", &self.home)
            .env_remove("BABYSIT_NAMESPACE")
            .env_remove("BABYSIT_SESSION_ID");
        if let Some(parent) = parent {
            command.env("BABYSIT_SESSION_ID", parent);
        }
        let run = command
            .args([
                "--host", host, "run", "--id", id, "--detach", "--", "sh", "-c", script,
            ])
            .output()
            .await
            .unwrap();
        assert!(
            run.status.success(),
            "{id}: {}",
            String::from_utf8_lossy(&run.stderr)
        );
    }

    /// `babysit parent -s child parent` here.
    async fn reparent(&self, child: &str, parent: &str) -> Output {
        cli(&self.home, &["parent", "-s", child, parent]).await
    }

    /// The `parent` of `id` on `host`, as `list --json` reports it.
    async fn parent_of(&self, host: &str, id: &str) -> Value {
        let list = cli(&self.home, &["--host", host, "list", "--json"]).await;
        let rows: Value = serde_json::from_slice(&list.stdout).unwrap();
        rows.as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .unwrap_or_else(|| panic!("{id} is listed on {host}"))["parent"]
            .clone()
    }

    async fn finish(self, local: &[&str], remote: &[&str]) {
        for id in local {
            let _ = cli(&self.home, &["kill", "-s", id]).await;
        }
        for id in remote {
            let _ = cli(&self.home, &["--host", "ts://box", "kill", "-s", id]).await;
        }
        let _ = std::fs::remove_dir_all(&self.home);
        let _ = std::fs::remove_dir_all(&self.remote);
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// A parent on another host is accepted after its ancestors, here back on
/// this host, are followed; the parent's host is reported.
#[tokio::test(flavor = "multi_thread")]
async fn parent_on_another_host_is_accepted() {
    let hosts = TwoHosts::new("xpok");
    hosts.start("local", "xchild", None, "sleep 30").await;
    hosts.start("local", "xroot", None, "sleep 30").await;
    hosts
        .start("ts://box", "xparent", Some("xroot"), "sleep 30")
        .await;
    let set = hosts.reparent("xchild", "xparent").await;
    assert!(set.status.success(), "{}", stderr(&set));
    let said = String::from_utf8_lossy(&set.stdout);
    assert!(
        said.contains("set parent of session xchild to xparent (on ts://box)"),
        "{said}"
    );
    assert_eq!(hosts.parent_of("local", "xchild").await, "xparent");
    hosts.finish(&["xchild", "xroot"], &["xparent"]).await;
}

/// A cycle through another host is refused, and so is a parent whose
/// ancestors already form one.
#[tokio::test(flavor = "multi_thread")]
async fn a_cycle_across_hosts_is_refused() {
    let hosts = TwoHosts::new("xpcyc");
    hosts.start("local", "cchild", None, "sleep 30").await;
    // cparent (here) -> cremote (ts://box) -> cchild (here).
    hosts
        .start("ts://box", "cremote", Some("cchild"), "sleep 30")
        .await;
    hosts
        .start("local", "cparent", Some("cremote"), "sleep 30")
        .await;
    let set = hosts.reparent("cchild", "cparent").await;
    assert!(!set.status.success());
    assert!(
        stderr(&set).contains("parent cparent would create a cycle"),
        "{}",
        stderr(&set)
    );
    assert_eq!(hosts.parent_of("local", "cchild").await, Value::Null);

    // cloop (here) and cloopr (ts://box) are each other's parent.
    hosts
        .start("local", "cloop", Some("cloopr"), "sleep 30")
        .await;
    hosts
        .start("ts://box", "cloopr", Some("cloop"), "sleep 30")
        .await;
    let set = hosts.reparent("cchild", "cloop").await;
    assert!(!set.status.success());
    assert!(
        stderr(&set).contains("the ancestors of cloop already form a cycle"),
        "{}",
        stderr(&set)
    );
    assert_eq!(hosts.parent_of("local", "cchild").await, Value::Null);
    hosts
        .finish(&["cchild", "cparent", "cloop"], &["cremote", "cloopr"])
        .await;
}

/// A parent on another host must be running there.
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_parent_on_another_host_is_refused() {
    let hosts = TwoHosts::new("xpdone");
    hosts.start("local", "dchild", None, "sleep 30").await;
    hosts.start("ts://box", "ddone", None, "exit 0").await;
    let wait = cli(&hosts.home, &["--host", "ts://box", "wait", "-s", "ddone"]).await;
    assert!(wait.status.success(), "{}", stderr(&wait));
    let set = hosts.reparent("dchild", "ddone").await;
    assert!(!set.status.success());
    assert!(
        stderr(&set).contains("parent ddone on ts://box is not running"),
        "{}",
        stderr(&set)
    );
    assert_eq!(hosts.parent_of("local", "dchild").await, Value::Null);
    hosts.finish(&["dchild"], &["ddone"]).await;
}

/// An id that is on no reachable host is refused, naming the host that
/// could not be read (ts://gone is offline), for the parent itself and for
/// an ancestor.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_host_on_the_path_is_refused() {
    let hosts = TwoHosts::new("xpgone");
    hosts.start("local", "uchild", None, "sleep 30").await;
    let set = hosts.reparent("uchild", "unowhere").await;
    assert!(!set.status.success());
    let error = stderr(&set);
    assert!(error.contains("cannot find parent unowhere"), "{error}");
    assert!(error.contains("ts://gone (offline)"), "{error}");

    hosts
        .start("ts://box", "uparent", Some("ulost"), "sleep 30")
        .await;
    let set = hosts.reparent("uchild", "uparent").await;
    assert!(!set.status.success());
    let error = stderr(&set);
    assert!(
        error.contains("cannot verify ancestor ulost of uparent"),
        "{error}"
    );
    assert!(error.contains("ts://gone (offline)"), "{error}");
    assert_eq!(hosts.parent_of("local", "uchild").await, Value::Null);
    hosts.finish(&["uchild"], &["uparent"]).await;
}

/// A host whose babysit does not report parents cannot be followed.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_too_old_to_report_parents_is_refused() {
    let hosts = TwoHosts::new("xpold");
    hosts.start("local", "ochild", None, "sleep 30").await;
    hosts.start("ts://box", "oparent", None, "sleep 30").await;
    // From now on ts://box lists its sessions without `parent`.
    std::fs::write(
        hosts.home.join("remote-babysit"),
        format!(
            "#!/bin/sh\nif [ \"$1\" = list ]; then HOME='{0}' '{1}' \"$@\" | grep -v '\"parent\":'; exit 0; fi\nHOME='{0}' exec '{1}' \"$@\"\n",
            hosts.remote.display(),
            bin().display()
        ),
    )
    .unwrap();
    let set = hosts.reparent("ochild", "oparent").await;
    assert!(!set.status.success());
    let error = stderr(&set);
    assert!(error.contains("cannot find parent oparent"), "{error}");
    assert!(
        error.contains("ts://box (babysit there is older than 0.25.0"),
        "{error}"
    );
    hosts.finish(&["ochild"], &["oparent"]).await;
}

/// A babysit on the child's host too old for parents on other hosts fails
/// there; the caller adds why.
#[tokio::test(flavor = "multi_thread")]
async fn an_old_babysit_on_the_childs_host_is_explained() {
    let home = short_home("xpoldchild");
    fake_serve(&home);
    std::fs::write(
        home.join("remote-babysit"),
        "#!/bin/sh\ncase \"$1\" in\n__remote-info) echo '{\"protocol\":1,\"version\":\"0.54.0\"}';;\n*) echo 'babysit: no session matching `p`' >&2; exit 1;;\nesac\n",
    )
    .unwrap();
    let set = cli(&home, &["--host", "ts://box", "parent", "-s", "c", "p"]).await;
    assert_eq!(set.status.code(), Some(1));
    let error = stderr(&set);
    assert!(error.contains("no session matching `p`"), "{error}");
    assert!(
        error.contains("ts://box runs babysit 0.54.0; a parent or ancestor on another host needs babysit 0.55.0"),
        "{error}"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// `cat --host` fetches a file larger than one block in blocks over several
/// connections and prints it in order, from `--offset` on; a smaller rest
/// takes one connection, and so does a remote babysit without `cat --size`.
#[tokio::test(flavor = "multi_thread")]
async fn cat_over_ts_fetches_large_files_in_blocks() {
    let home = short_home("tscat");
    let seen = fake_serve(&home);
    // Three 8 MiB blocks, the last one partial.
    let bytes: Vec<u8> = (0..(16u32 << 20) + 12_345)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    std::fs::write(home.join("big.bin"), &bytes).unwrap();
    let calls = || seen.lock().unwrap().len();

    let before = calls();
    let whole = cli(&home, &["--host", "ts://box", "cat", "~/big.bin"]).await;
    assert!(whole.status.success(), "{}", stderr(&whole));
    assert!(
        whole.stdout == bytes,
        "the blocks were not printed in order"
    );
    // The size, then three blocks, which wait for a turn.
    assert_eq!(calls() - before, 4);
    assert_eq!(BULK_CALLS.swap(0, Ordering::SeqCst), 3);

    let before = calls();
    let rest = cli(
        &home,
        &["--host", "ts://box", "cat", "--offset", "1000", "~/big.bin"],
    )
    .await;
    assert!(rest.status.success(), "{}", stderr(&rest));
    assert!(rest.stdout == bytes[1000..]);
    assert_eq!(calls() - before, 4);

    // Little left: one stream, which does not wait.
    BULK_CALLS.store(0, Ordering::SeqCst);
    let before = calls();
    let offset = (bytes.len() - 100).to_string();
    let tail = cli(
        &home,
        &[
            "--host",
            "ts://box",
            "cat",
            "--offset",
            &offset,
            "~/big.bin",
        ],
    )
    .await;
    assert!(tail.status.success(), "{}", stderr(&tail));
    assert!(tail.stdout == bytes[bytes.len() - 100..]);
    assert_eq!(calls() - before, 2);
    assert_eq!(BULK_CALLS.load(Ordering::SeqCst), 0);

    // A missing file fails with the remote's message, after the size alone.
    let missing = cli(&home, &["--host", "ts://box", "cat", "~/missing.bin"]).await;
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        stderr(&missing).contains("missing.bin"),
        "{}",
        stderr(&missing)
    );

    // An older remote babysit rejects `--size` as a usage error: one stream.
    let wrapper = std::fs::read_to_string(home.join("remote-babysit")).unwrap();
    std::fs::write(
        home.join("remote-babysit"),
        wrapper.replacen(
            "#!/bin/sh\n",
            "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = --size ] && { echo \"error: unexpected argument '--size'\" >&2; exit 2; }; done\n",
            1,
        ),
    )
    .unwrap();
    let before = calls();
    let old = cli(&home, &["--host", "ts://box", "cat", "~/big.bin"]).await;
    assert!(old.status.success(), "{}", stderr(&old));
    assert!(old.stdout == bytes);
    assert_eq!(calls() - before, 2);
    let _ = std::fs::remove_dir_all(&home);
}
