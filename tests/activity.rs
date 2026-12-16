#![cfg(unix)]

use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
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

/// Poll `list --json` until `id`'s row satisfies `done`.
fn wait_for_row(root: &Path, id: &str, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let row = row(root, id);
        if done(&row) {
            return row;
        }
        assert!(Instant::now() < deadline, "timed out: {row}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn start_sleeper(root: &Path, id: &str) {
    json(&cli(
        root,
        &[
            "run", "-d", "--json", "--no-tty", "--id", id, "--", "sleep", "30",
        ],
    ));
    wait_for_row(root, id, |row| row["status"] == "running");
}

#[test]
fn activity_command_sets_and_clears_and_list_reports_it_only_while_live() {
    let root = temp_root("activity");
    start_sleeper(&root, "live");

    // Never set: no field at all.
    let live = row(&root, "live");
    assert!(live.get("activity").is_none(), "{live}");

    let set = json(&cli(&root, &["activity", "-s", "live", "busy", "--json"]));
    assert_eq!(set, serde_json::json!({"id": "live", "activity": "busy"}));
    assert_eq!(row(&root, "live")["activity"], "busy");
    let stored = root.join(".babysit/sessions/live/activity");
    assert_eq!(std::fs::read_to_string(&stored).unwrap(), "busy");

    // Without -s, the session in $BABYSIT_SESSION_ID.
    let own = command(&root)
        .env("BABYSIT_SESSION_ID", "live")
        .args(["activity", "idle"])
        .output()
        .unwrap();
    assert!(own.status.success(), "{own:?}");
    assert_eq!(row(&root, "live")["activity"], "idle");

    // The library API reports it too.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let list = || {
        runtime
            .block_on(babysit::Babysit::new(root.join(".babysit")).list_sessions())
            .unwrap()
    };
    let sessions = list();
    let info = sessions.iter().find(|s| s.id == "live").unwrap();
    assert_eq!(info.activity, Some(babysit::session::Activity::Idle));

    let cleared = json(&cli(
        &root,
        &["activity", "-s", "live", "--clear", "--json"],
    ));
    assert_eq!(cleared, serde_json::json!({"id": "live", "activity": null}));
    let live = row(&root, "live");
    assert!(live.get("activity").is_none(), "{live}");
    assert!(!stored.exists());
    // Clearing again is fine.
    assert!(
        cli(&root, &["activity", "-s", "live", "--clear"])
            .status
            .success()
    );

    // Invalid uses are rejected.
    for args in [
        &["activity", "-s", "live", "working"][..],
        &["activity", "-s", "live"],
        &["activity", "-s", "live", "busy", "--clear"],
        &["activity", "busy"],
        &["activity", "-s", "nope", "busy"],
    ] {
        assert!(!cli(&root, args).status.success(), "{args:?}");
    }
    assert!(!root.join(".babysit/sessions/nope").exists());

    // A session that is not running reports no activity, whatever is stored.
    json(&cli(&root, &["activity", "-s", "live", "busy", "--json"]));
    assert_eq!(row(&root, "live")["activity"], "busy");
    cli(&root, &["kill", "-s", "live"]);
    let killed = wait_for_row(&root, "live", |row| row["alive"] == false);
    assert!(killed.get("activity").is_none(), "{killed}");
    assert_eq!(std::fs::read_to_string(&stored).unwrap(), "busy");
    let sessions = list();
    let info = sessions.iter().find(|s| s.id == "live").unwrap();
    assert_eq!(info.activity, None);
    // It can still be set (stored), but is still not reported.
    json(&cli(&root, &["activity", "-s", "live", "idle", "--json"]));
    let killed = row(&root, "live");
    assert!(killed.get("activity").is_none(), "{killed}");

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn wrapped_command_reports_its_own_activity() {
    let root = temp_root("activity-own");
    let script = format!(
        "'{bin}' activity busy && sleep 30",
        bin = bin().replace('\'', r"'\''")
    );
    json(&cli(
        &root,
        &[
            "run", "-d", "--json", "--no-tty", "--id", "own", "--", "sh", "-c", &script,
        ],
    ));
    wait_for_row(&root, "own", |row| row["activity"] == "busy");
    cli(&root, &["kill", "-s", "own"]);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn events_push_activity_changes_of_live_sessions() {
    let root = temp_root("activity-events");
    start_sleeper(&root, "ev");
    json(&cli(&root, &["activity", "-s", "ev", "idle", "--json"]));

    // A short interval and no sync requests: activity changes are not marked
    // in the registry, so every scan must check live sessions for them.
    let mut stream = command(&root)
        .args(["events", "--interval", "100ms"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let input = stream.stdin.take().unwrap();
    let mut lines = BufReader::new(stream.stdout.take().unwrap()).lines();
    let mut next = || -> Value { serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap() };
    assert_eq!(next()["type"], "hello");
    let snapshot = next();
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["sessions"][0]["id"], "ev");
    assert_eq!(snapshot["sessions"][0]["activity"], "idle");

    for activity in ["busy", "idle", "busy"] {
        json(&cli(&root, &["activity", "-s", "ev", activity, "--json"]));
        let changed = next();
        assert_eq!(changed["type"], "changed", "{changed}");
        assert_eq!(changed["session"]["activity"], activity, "{changed}");
    }

    json(&cli(&root, &["activity", "-s", "ev", "--clear", "--json"]));
    let changed = next();
    assert_eq!(changed["type"], "changed", "{changed}");
    assert!(changed["session"].get("activity").is_none(), "{changed}");

    // Once the session ends, its stored activity is no longer reported.
    json(&cli(&root, &["activity", "-s", "ev", "busy", "--json"]));
    assert_eq!(next()["session"]["activity"], "busy");
    cli(&root, &["kill", "-s", "ev"]);
    loop {
        let changed = next();
        assert_eq!(changed["type"], "changed", "{changed}");
        assert!(changed["session"].get("activity").is_none(), "{changed}");
        if changed["session"]["alive"] == false {
            break;
        }
    }

    let mut input = input;
    writeln!(input, "{{\"sync\":1}}").unwrap();
    assert_eq!(next(), serde_json::json!({"type":"synced", "sync":1}));
    drop(input);
    assert!(stream.wait().unwrap().success());
    std::fs::remove_dir_all(root).unwrap();
}
