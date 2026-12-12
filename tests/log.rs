#![cfg(unix)]

//! `log --raw --since/--until/--skip-json` against a finished session's log.

use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn temp_home(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "babysit-log-{label}-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
    ));
    fs::create_dir_all(&root).unwrap();
    root
}

#[derive(Clone, Copy)]
enum Worker {
    /// The session exited.
    Finished,
    /// The session runs; this test process stands in for its worker.
    Running,
    /// The session is `running`, but its worker is gone.
    Dead,
}

/// A finished session whose output log holds `log`.
fn write_session(home: &Path, id: &str, log: &[u8]) {
    write_session_as(home, id, log, Worker::Finished);
}

fn write_session_as(home: &Path, id: &str, log: &[u8], worker: Worker) {
    let dir = home.join(".babysit/sessions").join(id);
    fs::create_dir_all(&dir).unwrap();
    let now = chrono::Utc::now();
    let owner = match worker {
        Worker::Finished | Worker::Running => std::process::id(),
        Worker::Dead => {
            let mut child = Command::new("true").spawn().unwrap();
            child.wait().unwrap();
            child.id()
        }
    };
    let meta = json!({
        "id": id,
        "cmd": ["pi", "--mode", "rpc"],
        "babysit_pid": owner,
        "started_at": now,
        "tty": false,
    });
    fs::write(dir.join("meta.json"), meta.to_string()).unwrap();
    let finished = matches!(worker, Worker::Finished);
    let status = json!({
        "state": if finished { "exited" } else { "running" },
        "child_pid": null,
        "exit_code": if finished { Some(0) } else { None },
        "last_change": now,
    });
    fs::write(dir.join("status.json"), status.to_string()).unwrap();
    fs::write(dir.join("output.log"), log).unwrap();
}

fn log(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_babysit"))
        .env("HOME", home)
        .args(["log", "-s", "rpc"])
        .args(args)
        .output()
        .unwrap()
}

fn marker(n: usize) -> Vec<u8> {
    format!("\x1b_babysit-skip:{n}\x1b\\\n").into_bytes()
}

const START: &str = "{\"type\":\"agent_start\"}\n";
const UPDATE: &str = "{\"type\":\"message_update\",\"delta\":\"h\u{e9}\"}\n";
const TAIL: &str = "{\"type\":\"agent_end\",\"messages\":[";

fn agent_end() -> String {
    format!(
        "{{\"type\":\"agent_end\",\"messages\":[\"{}\"]}}\n",
        "x".repeat(600_000)
    )
}

fn response() -> String {
    format!(
        "{{\"id\":\"1\",\"type\":\"response\",\"command\":\"get_messages\",\"success\":true,\"data\":{{\"m\":\"{}\"}}}}\r\n",
        "y".repeat(300_000)
    )
}

fn sample() -> Vec<u8> {
    format!("{START}{}{UPDATE}{}{START}{TAIL}", agent_end(), response()).into_bytes()
}

const SKIP: [&str; 4] = [
    "--skip-json",
    "type=agent_end",
    "--skip-json",
    "type=response,command=get_messages",
];

#[test]
fn skip_json_replaces_lines_and_keeps_offsets() {
    let home = temp_home("skip");
    let bytes = sample();
    write_session_as(&home, "rpc", &bytes, Worker::Running);
    let (end, resp) = (agent_end(), response());

    let mut expected = START.as_bytes().to_vec();
    expected.extend(marker(end.len()));
    expected.extend(UPDATE.as_bytes());
    expected.extend(marker(resp.len()));
    expected.extend(START.as_bytes());

    // Whole log of a running session: the unfinished matching last line is
    // held back.
    let out = log(&home, &[&["--raw"][..], &SKIP].concat());
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, expected);

    // --json offset stops before the held-back line.
    let out = log(
        &home,
        &[&["--raw", "--since", "0", "--json"][..], &SKIP].concat(),
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["offset"], (bytes.len() - TAIL.len()) as u64);
    assert_eq!(v["text"].as_str().unwrap().as_bytes(), expected);
    assert_eq!(v["done"], false);

    // Once the session has finished (here: its worker died), the line will
    // never be complete: it is output unchanged and `offset` reaches the end.
    write_session_as(&home, "rpc", &bytes, Worker::Dead);
    let out = log(
        &home,
        &[&["--raw", "--since", "0", "--json"][..], &SKIP].concat(),
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let mut all = expected.clone();
    all.extend(TAIL.as_bytes());
    assert_eq!(v["offset"], bytes.len() as u64);
    assert_eq!(v["text"].as_str().unwrap().as_bytes(), all);
    assert_eq!(v["done"], true);
    write_session(&home, "rpc", &bytes);

    // --until inside the agent_end line completes it as a marker.
    let until = (START.len() + 10).to_string();
    let out = log(
        &home,
        &[
            &["--raw", "--since", "0", "--until", &until, "--json"][..],
            &SKIP,
        ]
        .concat(),
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let mut want = START.as_bytes().to_vec();
    want.extend(marker(end.len()));
    assert_eq!(v["text"].as_str().unwrap().as_bytes(), want);
    assert_eq!(v["offset"], (START.len() + end.len()) as u64);

    // --since inside a skippable line passes its rest unchanged.
    let since = (START.len() + end.len() + UPDATE.len() + 5).to_string();
    let until = (START.len() + end.len() + UPDATE.len() + 6).to_string();
    let out = log(
        &home,
        &[&["--raw", "--since", &since, "--until", &until][..], &SKIP].concat(),
    );
    assert_eq!(out.stdout, resp.as_bytes()[5..]);

    fs::remove_dir_all(&home).ok();
}

#[test]
fn raw_since_until_is_byte_exact() {
    let home = temp_home("exact");
    let bytes = b"a\xff\xfe\n\x1b[31mred\x1b[0m\nthird\nfour".to_vec();
    write_session(&home, "rpc", &bytes);

    let out = log(&home, &["--raw", "--since", "0"]);
    assert_eq!(out.stdout, bytes);
    let out = log(&home, &["--raw", "--since", "1", "--until", "4"]);
    assert_eq!(out.stdout, &bytes[1..4]);
    let out = log(&home, &["--raw", "--since", "0", "--until", "0", "--json"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["text"], "");
    assert_eq!(v["offset"], 0);
    let out = log(&home, &["--raw", "--since", "4", "--until", "6", "--json"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["text"], "\x1b[31mred\x1b[0m\n");
    assert_eq!(v["offset"], 17);
    // Without --raw the range is ANSI-stripped.
    let out = log(&home, &["--since", "4", "--until", "6"]);
    assert_eq!(out.stdout, b"red\n");

    fs::remove_dir_all(&home).ok();
}

#[test]
fn follow_with_skip_json_stops_when_the_worker_dies() {
    let home = temp_home("follow");
    let bytes = sample();
    // A running session whose worker is gone: `log -f` must not wait
    // forever, and outputs everything, the unfinished last line unchanged.
    write_session_as(&home, "rpc", &bytes, Worker::Dead);
    let mut child = Command::new(env!("CARGO_BIN_EXE_babysit"))
        .env("HOME", &home)
        .args(["log", "-s", "rpc", "-f", "--raw"])
        .args(SKIP)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            panic!("log -f did not stop after the worker died");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let mut expected = START.as_bytes().to_vec();
    expected.extend(marker(agent_end().len()));
    expected.extend(UPDATE.as_bytes());
    expected.extend(marker(response().len()));
    expected.extend(START.as_bytes());
    expected.extend(TAIL.as_bytes());
    assert_eq!(out.stdout, expected);
    fs::remove_dir_all(&home).ok();
}

#[test]
fn new_flags_reject_bad_combinations() {
    let home = temp_home("usage");
    write_session(&home, "rpc", b"x\n");
    for args in [
        &["--until", "5"][..],
        &["--since", "0", "--until", "5", "--follow"],
        &["--since", "0", "--until", "5", "--grep", "x"],
        &["--skip-json", "type=x"],
        &["--raw", "--skip-json", "type"],
        &["--raw", "--skip-json", "type=x", "--tail", "3"],
    ] {
        let out = log(&home, args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
    }
    fs::remove_dir_all(&home).ok();
}
