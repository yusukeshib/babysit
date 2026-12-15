#![cfg(unix)]
//! Worker lifecycle: launch failures, finalization on every exit path, signals
//! to the worker, and arguments the worker receives.

use babysit::Babysit;
use babysit::session::is_pid_alive;
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_babysit")
}

fn temp_root(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "babysit-{label}-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
    ));
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn cli(root: &Path, args: &[&str]) -> Output {
    Command::new(bin())
        .env("HOME", root)
        .env_remove("BABYSIT_SESSION_ID")
        .env_remove("BABYSIT_NAMESPACE")
        .args(args)
        .output()
        .unwrap()
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "invalid JSON ({error}): stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        )
    })
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn session_dir(root: &Path, id: &str) -> PathBuf {
    root.join(".babysit").join("sessions").join(id)
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn status_file(root: &Path, id: &str) -> Value {
    read_json(&session_dir(root, id).join("status.json"))
}

fn worker_pid(root: &Path, id: &str) -> u32 {
    read_json(&session_dir(root, id).join("meta.json"))["babysit_pid"]
        .as_u64()
        .unwrap() as u32
}

fn note(root: &Path, id: &str) -> Option<String> {
    std::fs::read_to_string(session_dir(root, id).join("note")).ok()
}

fn wait_until(timeout: Duration, what: &str, mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !predicate() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn start(root: &Path, args: &[&str]) -> String {
    let mut full = vec!["run", "-d", "--json"];
    full.extend(args);
    let started = cli(root, &full);
    assert!(started.status.success(), "{}", stderr(&started));
    json(&started)["id"].as_str().unwrap().to_string()
}

/// A command that kills its supervisor at once still launched a session: the
/// launch reports it (it may have run), and the session shows its worker as
/// gone. The kill can land before the worker records `running`; repeat to
/// cover that window.
#[test]
fn a_command_that_kills_its_worker_at_once_still_launches() {
    let root = temp_root("kills-worker");
    for tty in [false, true] {
        for _ in 0..10 {
            let mut args = vec!["run", "-d", "--json"];
            if !tty {
                args.push("--no-tty");
            }
            args.extend(["--", "sh", "-c", "kill -9 $PPID"]);
            let launched = cli(&root, &args);
            assert!(
                launched.status.success(),
                "launch failed (tty={tty}): {}",
                stderr(&launched)
            );
            assert!(json(&launched)["id"].is_string());
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}

/// A command that cannot be started fails the launch with the reason, and the
/// session records a shell-style exit code instead of a silent success.
#[test]
fn spawn_failure_fails_the_launch_and_records_the_cause() {
    let root = temp_root("spawn-failure");
    let not_executable = root.join("not-executable");
    std::fs::write(&not_executable, "#!/bin/sh\n").unwrap();
    let not_executable = not_executable.to_str().unwrap().to_string();
    for (tty, command, code) in [
        (true, "babysit-no-such-command-xyz", 127),
        (false, "babysit-no-such-command-xyz", 127),
        (true, not_executable.as_str(), 126),
        (false, not_executable.as_str(), 126),
    ] {
        let id = format!("fail-{}-{code}", if tty { "pty" } else { "pipe" });
        let mut args = vec!["run", "-d", "--json", "--id", &id];
        if !tty {
            args.push("--no-tty");
        }
        args.extend(["--", command]);
        let launched = cli(&root, &args);
        assert!(
            !launched.status.success(),
            "launch of {command} (tty={tty}) succeeded: {}",
            String::from_utf8_lossy(&launched.stdout)
        );
        assert!(
            stderr(&launched).contains("failed to start"),
            "{}",
            stderr(&launched)
        );
        let status = status_file(&root, &id);
        assert_eq!(status["state"], "exited");
        assert_eq!(status["exit_code"], code, "{command} (tty={tty})");
        let note = note(&root, &id).expect("the cause is recorded as the note");
        assert!(note.contains("failed to start"), "{note}");
        let waited = cli(&root, &["wait", "-s", &id]);
        assert_eq!(waited.status.code(), Some(code), "{}", stderr(&waited));
    }

    // The foreground form fails the same way instead of exiting 0.
    let foreground = cli(&root, &["run", "--", "babysit-no-such-command-xyz"]);
    assert!(!foreground.status.success());
    assert!(stderr(&foreground).contains("failed to start"));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn run_requires_a_command() {
    let root = temp_root("empty-command");
    for args in [
        &["run", "-d", "--json"][..],
        &["run", "-d", "--json", "--"][..],
    ] {
        let launched = cli(&root, args);
        assert_eq!(launched.status.code(), Some(2), "{}", stderr(&launched));
    }
    assert!(!root.join(".babysit").join("sessions").exists());
    std::fs::remove_dir_all(root).unwrap();
}

/// `wait` never turns an exit without a recorded code into success.
#[test]
fn wait_reports_failure_for_an_exit_without_a_code() {
    let root = temp_root("wait-no-code");
    let dir = session_dir(&root, "nocode");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("meta.json"),
        r#"{"id":"nocode","cmd":["x"],"babysit_pid":1,"started_at":"2026-01-01T00:00:00Z"}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("status.json"),
        r#"{"state":"exited","child_pid":null,"exit_code":null,"last_change":"2026-01-01T00:00:00Z"}"#,
    )
    .unwrap();
    let waited = cli(&root, &["wait", "-s", "nocode"]);
    assert_eq!(waited.status.code(), Some(1));
    std::fs::remove_dir_all(root).unwrap();
}

/// Writing to a pipe whose reader is gone must not kill the worker (SIGPIPE).
#[test]
fn send_to_a_closed_stdin_pipe_does_not_kill_the_worker() {
    let root = temp_root("sigpipe-send");
    let id = start(
        &root,
        &[
            "--no-tty",
            "--",
            "sh",
            "-c",
            "exec 0<&-; echo ready; exec sleep 30",
        ],
    );
    wait_until(Duration::from_secs(5), "the child to close stdin", || {
        std::fs::read(session_dir(&root, &id).join("output.log"))
            .is_ok_and(|log| log.starts_with(b"ready"))
    });
    let worker = worker_pid(&root, &id);
    for _ in 0..3 {
        let _ = cli(&root, &["send", "-s", &id, "hello"]);
    }
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        is_pid_alive(worker),
        "the worker died writing to a closed pipe"
    );
    assert_eq!(status_file(&root, &id)["state"], "running");
    let killed = cli(&root, &["kill", "-s", &id, "--json"]);
    assert!(killed.status.success(), "{}", stderr(&killed));
    std::fs::remove_dir_all(root).unwrap();
}

/// A `--view-cmd` formatter that exits early must not take the worker down.
#[test]
fn view_formatter_exit_does_not_kill_the_worker() {
    let root = temp_root("sigpipe-view");
    let id = start(&root, &["--no-tty", "--view-cmd", "exit 0", "--", "yes"]);
    // A backlog larger than a pipe buffer makes the feed write block until
    // the formatter is gone.
    wait_until(Duration::from_secs(5), "a 1 MiB backlog", || {
        std::fs::metadata(session_dir(&root, &id).join("output.log"))
            .is_ok_and(|m| m.len() > 1 << 20)
    });
    let worker = worker_pid(&root, &id);
    let mut attach = Command::new(bin())
        .env("HOME", &root)
        .args(["attach", "-s", &id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while attach.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = attach.kill();
    let _ = attach.wait();
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        is_pid_alive(worker),
        "the worker died feeding an exited formatter"
    );
    assert_eq!(status_file(&root, &id)["state"], "running");
    let killed = cli(&root, &["kill", "-s", &id, "--json"]);
    assert!(killed.status.success(), "{}", stderr(&killed));
    std::fs::remove_dir_all(root).unwrap();
}

/// The attach client stops when its stdout reader goes away instead of
/// hanging on (or dying from) a broken pipe.
#[test]
fn attach_stops_when_its_stdout_closes() {
    let root = temp_root("attach-epipe");
    let id = start(&root, &["--no-tty", "--", "yes"]);
    let mut attach = Command::new(bin())
        .env("HOME", &root)
        .args(["attach", "-s", &id])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdout = attach.stdout.take().unwrap();
    let mut buf = [0u8; 64];
    stdout.read_exact(&mut buf).unwrap();
    drop(stdout);
    let deadline = Instant::now() + Duration::from_secs(5);
    while attach.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "attach kept running");
        std::thread::sleep(Duration::from_millis(20));
    }
    let worker = worker_pid(&root, &id);
    assert!(is_pid_alive(worker));
    let killed = cli(&root, &["kill", "-s", &id, "--json"]);
    assert!(killed.status.success(), "{}", stderr(&killed));
    std::fs::remove_dir_all(root).unwrap();
}

/// Values that start with `-` reach the worker as values, not flags.
#[test]
fn hyphen_leading_values_reach_the_worker() {
    let root = temp_root("hyphen-values");
    let id = start(
        &root,
        &[
            "--id=-d",
            "--namespace=--no-tty",
            "--view-cmd=-d",
            "--no-tty",
            "--",
            "true",
        ],
    );
    assert_eq!(id, "-d");
    let meta = read_json(&session_dir(&root, &id).join("meta.json"));
    assert_eq!(meta["namespace"], "--no-tty");
    std::fs::remove_dir_all(root).unwrap();
}

/// SIGTERM to the worker terminates the command and records a terminal state.
#[test]
fn signals_to_the_worker_finalize_the_session() {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    for signal in [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP] {
        let root = temp_root("worker-signal");
        let id = start(&root, &["--no-tty", "--", "sleep", "30"]);
        let worker = worker_pid(&root, &id);
        let child = status_file(&root, &id)["child_pid"].as_u64().unwrap() as u32;
        kill(Pid::from_raw(worker as i32), signal).unwrap();
        wait_until(Duration::from_secs(5), "the worker to exit", || {
            !is_pid_alive(worker)
        });
        let status = status_file(&root, &id);
        assert_eq!(status["state"], "killed", "{signal:?}: {status}");
        assert!(status["child_pid"].is_null());
        wait_until(Duration::from_secs(2), "the command to exit", || {
            !is_pid_alive(child)
        });
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// A restart whose command can no longer start reports the failure and
/// finalizes the session instead of leaving it `running` with no worker.
#[test]
fn failed_restart_is_reported_and_finalized() {
    let root = temp_root("restart-failure");
    let script = root.join("serve.sh");
    std::fs::write(&script, "#!/bin/sh\necho started\nexec sleep 30\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let id = start(&root, &["--no-tty", "--", script.to_str().unwrap()]);
    let worker = worker_pid(&root, &id);

    // A working restart answers once the new command runs.
    let restarted = cli(&root, &["restart", "-s", &id, "--json"]);
    assert!(restarted.status.success(), "{}", stderr(&restarted));
    let restarted = json(&restarted);
    assert_eq!(restarted["restart"], "done", "{restarted}");
    assert_eq!(
        restarted["child_pid"],
        status_file(&root, &id)["child_pid"],
        "{restarted}"
    );

    std::fs::remove_file(&script).unwrap();
    let failed = cli(&root, &["restart", "-s", &id, "--json"]);
    assert!(!failed.status.success());
    assert!(stderr(&failed).contains("serve.sh"), "{}", stderr(&failed));
    wait_until(Duration::from_secs(5), "the worker to exit", || {
        !is_pid_alive(worker)
    });
    let status = status_file(&root, &id);
    assert_eq!(status["state"], "killed", "{status}");
    assert_eq!(status["exit_code"], 1, "{status}");
    let note = note(&root, &id).expect("the failure is recorded as the note");
    assert!(note.contains("serve.sh"), "{note}");
    std::fs::remove_dir_all(root).unwrap();
}

/// Kill and restart requests that reach the worker after its command exited
/// get the race error, not a broken response.
#[test]
fn requests_after_exit_get_the_race_error() {
    let root = temp_root("late-requests");
    // A background child keeps the output pipe open, so the worker spends its
    // bounded output drain (500ms) after the command exits.
    let id = start(
        &root,
        &["--no-tty", "--", "sh", "-c", "sleep 3 & sleep 0.3; exit 3"],
    );
    std::thread::sleep(Duration::from_millis(450));
    let late: Vec<_> = ["restart", "kill"]
        .into_iter()
        .map(|action| {
            let child = Command::new(bin())
                .env("HOME", &root)
                .args([action, "-s", &id, "--json"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            (action, child)
        })
        .collect();
    for (action, child) in late {
        let late = child.wait_with_output().unwrap();
        assert!(!late.status.success(), "{action} succeeded");
        let message = stderr(&late);
        assert!(
            message.contains(&format!("session finished before {action}")),
            "{action}: {message}"
        );
    }
    wait_until(Duration::from_secs(5), "the terminal status", || {
        status_file(&root, &id)["state"] == "exited"
    });
    assert_eq!(status_file(&root, &id)["exit_code"], 3);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn missing_cwd_is_reported_as_the_directory() {
    let root = temp_root("missing-cwd");
    let missing = root.join("no-such-dir");
    let launched = cli(
        &root,
        &[
            "run",
            "-d",
            "--json",
            "--cwd",
            missing.to_str().unwrap(),
            "--",
            "true",
        ],
    );
    assert!(!launched.status.success());
    assert!(
        stderr(&launched).contains(missing.to_str().unwrap()),
        "{}",
        stderr(&launched)
    );
    std::fs::remove_dir_all(root).unwrap();
}

/// `--env` values reach the wrapped command but are not in the worker's argv.
#[test]
fn env_is_not_passed_on_the_worker_command_line() {
    let root = temp_root("env-argv");
    let id = start(
        &root,
        &[
            "--no-tty",
            "--env",
            "BABYSIT_TEST_SECRET=hunter2",
            "--",
            "sh",
            "-c",
            "echo \"value=$BABYSIT_TEST_SECRET\"; env | grep -c '^BABYSIT_WORKER'; echo ready; exec sleep 30",
        ],
    );
    let log = session_dir(&root, &id).join("output.log");
    wait_until(Duration::from_secs(5), "the command output", || {
        std::fs::read_to_string(&log).is_ok_and(|text| text.contains("ready\n"))
    });
    let text = std::fs::read_to_string(&log).unwrap();
    assert_eq!(text, "value=hunter2\n0\nready\n");
    let worker = worker_pid(&root, &id);
    let ps = Command::new("ps")
        .args(["-ww", "-o", "args=", "-p", &worker.to_string()])
        .output()
        .unwrap();
    let args = String::from_utf8_lossy(&ps.stdout);
    assert!(args.contains("--detached-id"), "{args}");
    assert!(!args.contains("hunter2"), "{args}");
    let killed = cli(&root, &["kill", "-s", &id, "--json"]);
    assert!(killed.status.success(), "{}", stderr(&killed));
    std::fs::remove_dir_all(root).unwrap();
}

/// Start `true` as a library embedder would, detached, with `cwd`.
async fn embedded_run(bs: &Babysit, cwd: Option<PathBuf>) -> i32 {
    tokio::time::timeout(
        Duration::from_secs(20),
        bs.run_with_environment(
            vec!["true".into()],
            Some("embedded".into()),
            true,
            None,
            true,
            None,
            None,
            None,
            None,
            false,
            cwd,
            Vec::new(),
            None,
            None,
            None,
        ),
    )
    .await
    .expect("launch timed out")
    .expect("launch failed")
}

/// A library embedder with a relative state root and a different `cwd` still
/// finds the session it started.
#[tokio::test]
async fn embedder_relative_root_with_cwd_registers() {
    let cwd = temp_root("embedder-cwd");
    let relative = PathBuf::from("target").join(format!(
        "babysit-relative-root-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
    ));
    assert!(relative.is_relative());
    let bs = Babysit::new(&relative).with_supervisor_exe(bin());
    assert_eq!(embedded_run(&bs, Some(cwd.clone())).await, 0);
    assert!(relative.join("sessions/embedded/meta.json").exists());
    assert!(!cwd.join(&relative).exists());
    std::fs::remove_dir_all(&relative).unwrap();
    std::fs::remove_dir_all(cwd).unwrap();
}

/// A finished worker does not stay a zombie of the process that started it
/// (a zombie answers `kill(pid, 0)`, so it would look alive forever).
#[tokio::test]
async fn embedder_reaps_finished_workers() {
    let root = temp_root("embedder-reap");
    let bs = Babysit::new(&root).with_supervisor_exe(bin());
    assert_eq!(embedded_run(&bs, None).await, 0);
    let worker = read_json(&root.join("sessions/embedded/meta.json"))["babysit_pid"]
        .as_u64()
        .unwrap() as u32;
    let deadline = Instant::now() + Duration::from_secs(5);
    while is_pid_alive(worker) {
        assert!(
            Instant::now() < deadline,
            "the finished worker was never reaped"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    std::fs::remove_dir_all(root).unwrap();
}

/// `babysit host-label` and `babysit host-description` set, show and clear
/// this host's label and description, and `__remote-info` (what `babysit
/// hosts` probes) reports them.
#[test]
fn host_label_and_description_are_set_shown_reported_and_cleared() {
    let root = temp_root("host-label");
    let info = |root: &Path| json(&cli(root, &["__remote-info"]));
    for (command, key) in [("host-label", "label"), ("host-description", "description")] {
        assert_eq!(info(&root).get(key), None, "{key} absent without one");
        assert_eq!(json(&cli(&root, &[command, "--json"]))[key], Value::Null);
        let set = cli(&root, &[command, "  Work\n Mac "]);
        assert!(set.status.success(), "{}", stderr(&set));
        assert_eq!(String::from_utf8_lossy(&set.stdout).trim(), "Work Mac");
        assert_eq!(
            String::from_utf8_lossy(&cli(&root, &[command]).stdout).trim(),
            "Work Mac"
        );
        assert_eq!(info(&root)[key], "Work Mac");
        let empty = cli(&root, &[command, " "]);
        assert!(!empty.status.success());
        assert!(
            stderr(&empty).contains("must not be empty"),
            "{}",
            stderr(&empty)
        );
    }
    // Each is cleared on its own.
    let cleared = cli(&root, &["host-label", "--clear", "--json"]);
    assert!(cleared.status.success(), "{}", stderr(&cleared));
    assert_eq!(json(&cleared)["label"], Value::Null);
    assert_eq!(info(&root).get("label"), None);
    assert_eq!(info(&root)["description"], "Work Mac");
    let cleared = cli(&root, &["host-description", "--clear", "--json"]);
    assert!(cleared.status.success(), "{}", stderr(&cleared));
    assert_eq!(json(&cleared)["description"], Value::Null);
    assert_eq!(info(&root).get("description"), None);
    let _ = std::fs::remove_dir_all(&root);
}
