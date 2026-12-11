#![cfg(unix)]

use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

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

fn command(root: &Path) -> Command {
    let mut command = Command::new(bin());
    command
        .env("HOME", root)
        .env_remove("BABYSIT_NAMESPACE")
        .env_remove("BABYSIT_SESSION_ID");
    command
}

fn cli(root: &Path, args: &[&str]) -> Output {
    command(root).args(args).output().unwrap()
}

fn json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn row(root: &Path, id: &str) -> Value {
    json(&cli(root, &["list", "--json"]))
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == id)
        .unwrap_or_else(|| panic!("session {id} is listed"))
        .clone()
}

#[test]
fn run_title_is_listed_and_title_command_sets_replaces_and_clears() {
    let root = temp_root("title");
    let started = json(&cli(
        &root,
        &[
            "run",
            "-d",
            "--json",
            "--no-tty",
            "--id",
            "titled",
            "--title",
            "  build\tand\n test  ",
            "--",
            "sleep",
            "30",
        ],
    ));
    assert_eq!(started["id"], "titled");
    assert_eq!(row(&root, "titled")["title"], "build and test");
    let stored = root.join(".babysit/sessions/titled/title");
    assert_eq!(std::fs::read_to_string(&stored).unwrap(), "build and test");

    // The text table shows the title instead of the command.
    let table = String::from_utf8(cli(&root, &["ls"]).stdout).unwrap();
    let line = table.lines().find(|l| l.starts_with("titled")).unwrap();
    assert!(line.ends_with("build and test"), "{line}");
    assert!(!line.contains("sleep"), "{line}");

    // A title starting with `-` survives the worker re-exec.
    json(&cli(
        &root,
        &[
            "run",
            "-d",
            "--json",
            "--no-tty",
            "--id",
            "dash",
            "--title=-v mode",
            "--",
            "true",
        ],
    ));
    assert_eq!(row(&root, "dash")["title"], "-v mode");

    // Without --title there is no title file and the row reports null.
    json(&cli(
        &root,
        &[
            "run", "-d", "--json", "--no-tty", "--id", "plain", "--", "true",
        ],
    ));
    let plain = row(&root, "plain");
    assert!(plain["title"].is_null(), "{plain}");
    assert!(!root.join(".babysit/sessions/plain/title").exists());
    let table = String::from_utf8(cli(&root, &["ls"]).stdout).unwrap();
    let line = table.lines().find(|l| l.starts_with("plain")).unwrap();
    assert!(line.ends_with("true"), "{line}");

    // An empty title is rejected before anything starts.
    let empty = cli(
        &root,
        &[
            "run", "-d", "--id", "empty", "--title", " \n\t ", "--", "true",
        ],
    );
    assert!(!empty.status.success());
    assert!(String::from_utf8_lossy(&empty.stderr).contains("title must not be empty"));
    assert!(!root.join(".babysit/sessions/empty").exists());

    // Set, replace and clear on a finished session.
    assert!(
        cli(&root, &["wait", "-s", "plain", "--timeout", "5s"])
            .status
            .success()
    );
    let set = json(&cli(
        &root,
        &["title", "-s", "plain", "first\r\ntitle", "--json"],
    ));
    assert_eq!(
        set,
        serde_json::json!({"id": "plain", "title": "first title"})
    );
    assert_eq!(row(&root, "plain")["title"], "first title");
    let human = cli(&root, &["title", "-s", "plain", "second"]);
    assert!(human.status.success());
    assert_eq!(row(&root, "plain")["title"], "second");
    let cleared = json(&cli(&root, &["title", "-s", "plain", "--clear", "--json"]));
    assert_eq!(cleared, serde_json::json!({"id": "plain", "title": null}));
    assert!(row(&root, "plain")["title"].is_null());
    // Clearing again is fine.
    assert!(
        cli(&root, &["title", "-s", "plain", "--clear"])
            .status
            .success()
    );

    // Invalid uses are rejected.
    assert!(
        !cli(&root, &["title", "-s", "plain", "   "])
            .status
            .success()
    );
    assert!(!cli(&root, &["title", "-s", "plain"]).status.success());
    assert!(
        !cli(&root, &["title", "-s", "plain", "x", "--clear"])
            .status
            .success()
    );
    assert!(!cli(&root, &["title", "-s", "nope", "x"]).status.success());
    assert!(!root.join(".babysit/sessions/nope").exists());

    // The library API reports the title too.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let sessions = runtime
        .block_on(babysit::Babysit::new(root.join(".babysit")).list_sessions())
        .unwrap();
    let titled = sessions.iter().find(|s| s.id == "titled").unwrap();
    assert_eq!(titled.title.as_deref(), Some("build and test"));

    cli(&root, &["kill", "-s", "titled"]);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn events_snapshot_and_changes_include_the_title() {
    let root = temp_root("title-events");
    json(&cli(
        &root,
        &[
            "run", "-d", "--json", "--no-tty", "--id", "ev", "--title", "watch me", "--", "true",
        ],
    ));
    assert!(
        cli(&root, &["wait", "-s", "ev", "--timeout", "5s"])
            .status
            .success()
    );
    let mut stream = command(&root)
        .args(["events", "--interval", "1h"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = stream.stdin.take().unwrap();
    let mut lines = BufReader::new(stream.stdout.take().unwrap()).lines();
    let mut next = || -> Value { serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap() };
    assert_eq!(next()["type"], "hello");
    let snapshot = next();
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["sessions"][0]["id"], "ev");
    assert_eq!(snapshot["sessions"][0]["title"], "watch me");

    json(&cli(&root, &["title", "-s", "ev", "renamed", "--json"]));
    writeln!(input, "{{\"sync\":1}}").unwrap();
    let changed = next();
    assert_eq!(changed["type"], "changed");
    assert_eq!(changed["session"]["title"], "renamed");
    assert_eq!(next(), serde_json::json!({"type":"synced", "sync":1}));

    json(&cli(&root, &["title", "-s", "ev", "--clear", "--json"]));
    writeln!(input, "{{\"sync\":2}}").unwrap();
    let changed = next();
    assert_eq!(changed["type"], "changed");
    assert!(changed["session"]["title"].is_null());
    assert_eq!(next(), serde_json::json!({"type":"synced", "sync":2}));

    drop(input);
    assert!(stream.wait().unwrap().success());
    std::fs::remove_dir_all(root).unwrap();
}
