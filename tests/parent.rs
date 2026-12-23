#![cfg(unix)]

//! A session records the session it was started from (`parent`), taken
//! from the `$BABYSIT_SESSION_ID` its `run` inherits, through any number of
//! processes in between.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_babysit")
}

fn temp_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "babysit-parent-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
    ));
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn cli(root: &Path, args: &[&str]) -> Output {
    Command::new(bin())
        .env("HOME", root)
        .env_remove("BABYSIT_NAMESPACE")
        .env_remove("BABYSIT_SESSION_ID")
        .args(args)
        .output()
        .unwrap()
}

fn json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn wait_for_session(root: &Path, id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(s) = session(root, id) {
            break s;
        }
        assert!(Instant::now() < deadline, "session {id} never started");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn session(root: &Path, id: &str) -> Option<Value> {
    json(&cli(root, &["list", "--json"]))
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == id)
        .cloned()
}

#[test]
fn a_session_started_inside_another_records_it_as_its_parent() {
    let root = temp_root();
    // The outer session starts the inner one through a shell, as an agent's
    // tool would.
    let script = format!(
        "sh -c '{} run -d --json --no-tty --id inner -- sleep 30'",
        bin()
    );
    let outer = json(&cli(
        &root,
        &["run", "-d", "--json", "--no-tty", "--", "sh", "-c", &script],
    ))["id"]
        .as_str()
        .unwrap()
        .to_string();
    // A generated id: 12 lowercase letters and digits.
    assert_eq!(outer.len(), 12, "{outer}");
    assert!(
        outer
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()),
        "{outer}"
    );

    let inner = wait_for_session(&root, "inner");
    assert_eq!(inner["parent"], outer.as_str());
    // Started from outside any session: no parent.
    assert_eq!(session(&root, &outer).unwrap()["parent"], Value::Null);

    cli(&root, &["kill", "-s", "inner"]);
    cli(&root, &["kill", "-s", &outer]);
    std::fs::remove_dir_all(root).unwrap();
}

/// `status --json` reports the current parent, so a session can read its own
/// link after `babysit parent` changed it (the pi extension's idle reap does).
#[test]
fn status_reports_the_current_parent() {
    let root = temp_root();
    for id in ["p", "c"] {
        json(&cli(
            &root,
            &[
                "run", "-d", "--json", "--no-tty", "--id", id, "--", "sleep", "30",
            ],
        ));
    }
    let parent = |root: &Path| {
        json(&cli(root, &["status", "-s", "c", "--json"]))["status"]
            .get("parent")
            .cloned()
            .expect("status --json has a parent field")
    };
    assert_eq!(parent(&root), Value::Null);
    assert!(cli(&root, &["parent", "-s", "c", "p"]).status.success());
    assert_eq!(parent(&root), "p");
    assert!(
        cli(&root, &["parent", "-s", "c", "--clear"])
            .status
            .success()
    );
    assert_eq!(parent(&root), Value::Null);

    // A finished session still reports it (the status is read from disk).
    assert!(cli(&root, &["parent", "-s", "c", "p"]).status.success());
    cli(&root, &["kill", "-s", "c"]);
    assert_eq!(parent(&root), "p");

    cli(&root, &["kill", "-s", "p"]);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn no_parent_records_none_inside_a_session() {
    let root = temp_root();
    // Started from inside `outer` with --no-parent, `top` records no parent
    // (its detached worker inherits outer's $BABYSIT_SESSION_ID too). What
    // `top` starts still records `top`.
    let script = format!(
        "sh -c '{bin} run -d --json --no-tty --no-parent --id top -- {bin} run -d --no-tty --id child -- sleep 30'",
        bin = bin()
    );
    json(&cli(
        &root,
        &[
            "run", "-d", "--json", "--no-tty", "--id", "outer", "--", "sh", "-c", &script,
        ],
    ));

    let child = wait_for_session(&root, "child");
    assert_eq!(child["parent"], "top");
    assert_eq!(session(&root, "top").unwrap()["parent"], Value::Null);

    // --no-parent and --parent conflict.
    let both = cli(
        &root,
        &["run", "--no-parent", "--parent=outer", "--", "true"],
    );
    assert!(!both.status.success());
    assert!(
        String::from_utf8_lossy(&both.stderr).contains("cannot be used with"),
        "{}",
        String::from_utf8_lossy(&both.stderr)
    );

    for id in ["child", "top", "outer"] {
        cli(&root, &["kill", "-s", id]);
    }
    std::fs::remove_dir_all(root).unwrap();
}
