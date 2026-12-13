#![cfg(all(unix, feature = "tailnet"))]

//! `list --recent` and `events --recent`, locally and over `--host`.

mod common;

use common::{FakeServe, Fault, HOST, bin, blocking};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// Write a session's files directly, so its last change can lie in the past.
fn write_session(home: &Path, id: &str, owner: u32, state: &str, days_ago: i64) {
    let dir = home.join(".babysit/sessions").join(id);
    fs::create_dir_all(&dir).unwrap();
    let changed = chrono::Utc::now() - chrono::Duration::days(days_ago);
    let meta = json!({
        "id": id,
        "cmd": ["cmd", id],
        "babysit_pid": owner,
        "started_at": changed,
        "tty": false,
    });
    fs::write(dir.join("meta.json"), meta.to_string()).unwrap();
    let terminal = matches!(state, "exited" | "killed");
    let status = json!({
        "state": state,
        "child_pid": null,
        "exit_code": if terminal { Some(0) } else { None },
        "last_change": changed,
    });
    fs::write(dir.join("status.json"), status.to_string()).unwrap();
}

/// A home with old and new finished sessions, a dead one and a live one.
fn sample_home(root: &Path) -> std::process::Child {
    let mut dead = Command::new("true").spawn().unwrap();
    dead.wait().unwrap();
    let live = Command::new("sleep").arg("60").spawn().unwrap();
    write_session(root, "old-exited", 1, "exited", 3);
    write_session(root, "old-killed", 1, "killed", 2);
    write_session(root, "new-exited", 1, "exited", 0);
    write_session(root, "old-dead", dead.id(), "running", 5);
    write_session(root, "old-live", live.id(), "running", 5);
    live
}

fn command(root: &Path) -> Command {
    let mut command = Command::new(bin());
    command
        .env("HOME", root)
        .env_remove("BABYSIT_NAMESPACE")
        .env_remove("BABYSIT_SESSION_ID");
    command
}

fn run(root: &Path, args: &[&str]) -> Output {
    command(root)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn sorted_ids(rows: &Value) -> Vec<String> {
    let mut ids: Vec<String> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

fn list_ids(root: &Path, args: &[&str]) -> Vec<String> {
    let output = run(root, args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    sorted_ids(&serde_json::from_slice(&output.stdout).unwrap())
}

const RECENT: [&str; 3] = ["new-exited", "old-dead", "old-live"];

#[tokio::test(flavor = "multi_thread")]
async fn list_recent_keeps_unfinished_and_recently_changed_sessions() {
    let serve = FakeServe::start("list", Fault::None);
    let root = serve.home.clone();
    blocking(move || {
        let _serve = &serve;
        let mut live = sample_home(&root);

        assert_eq!(list_ids(&root, &["list", "--json"]).len(), 5);
        assert_eq!(
            list_ids(&root, &["list", "--json", "--recent", "1d"]),
            RECENT
        );
        assert_eq!(
            list_ids(&root, &["list", "--json", "--recent", "4d"]),
            [
                "new-exited",
                "old-dead",
                "old-exited",
                "old-killed",
                "old-live"
            ]
        );
        // The dead session is reported as dead.
        let output = run(&root, &["list", "--json", "--recent", "1d"]);
        let rows: Value = serde_json::from_slice(&output.stdout).unwrap();
        let dead = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "old-dead")
            .unwrap();
        assert_eq!(dead["status"], "dead");
        // The text view filters too.
        let text = String::from_utf8(run(&root, &["list", "--recent", "1d"]).stdout).unwrap();
        assert!(text.contains("new-exited") && !text.contains("old-exited"));

        // Forwarded over --host.
        assert_eq!(
            list_ids(&root, &["--host", HOST, "list", "--json", "--recent", "1d"]),
            RECENT
        );

        // A bad age is a usage error.
        let bad = run(&root, &["list", "--json", "--recent", "soon"]);
        assert!(!bad.status.success());

        live.kill().unwrap();
        live.wait().unwrap();
    })
    .await;
}

/// Give session `id` a command whose script is long (and not ASCII, so that a
/// cut must find a character boundary).
fn write_long_cmd(home: &Path, id: &str) {
    let path = home.join(".babysit/sessions").join(id).join("meta.json");
    let mut meta: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    meta["cmd"] = json!(["bash", "-c", format!("e{}", "é".repeat(1000))]);
    fs::write(&path, meta.to_string()).unwrap();
}

/// `--cmd-max 4` of [`write_long_cmd`]'s command: `e` and the one whole `é`
/// that fit in 4 bytes, then `…`.
fn short_cmd() -> Value {
    json!(["bash", "-c", "eé…"])
}

fn row<'a>(rows: &'a Value, id: &str) -> &'a Value {
    rows.as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn list_cmd_max_shortens_long_cmd_elements_locally_and_over_host() {
    let serve = FakeServe::start("list-cmd-max", Fault::None);
    let root = serve.home.clone();
    blocking(move || {
        let _serve = &serve;
        let mut live = sample_home(&root);
        write_long_cmd(&root, "old-live");

        let full = run(&root, &["list", "--json"]);
        let rows: Value = serde_json::from_slice(&full.stdout).unwrap();
        assert_eq!(
            row(&rows, "old-live")["cmd"][2].as_str().unwrap().len(),
            2001
        );

        for host in [None, Some(HOST)] {
            let mut args = Vec::new();
            if let Some(host) = host {
                args.extend(["--host", host]);
            }
            args.extend(["list", "--json", "--cmd-max", "4"]);
            let output = run(&root, &args);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let rows: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(row(&rows, "old-live")["cmd"], short_cmd(), "host {host:?}");
            // Elements within the limit (`cmd`) are unchanged.
            assert_eq!(row(&rows, "old-dead")["cmd"], json!(["cmd", "old-…"]));
        }

        live.kill().unwrap();
        live.wait().unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn events_cmd_max_shortens_snapshots_and_changes_locally_and_over_host() {
    let serve = FakeServe::start("events-cmd-max", Fault::None);
    let root = serve.home.clone();
    blocking(move || {
        let _serve = &serve;
        let home = root.clone();
        let mut live = sample_home(&root);
        write_long_cmd(&home, "old-live");
        for host in [None, Some(HOST)] {
            let mut events = command(&root);
            if let Some(host) = host {
                events.args(["--host", host]);
            }
            let mut child = events
                .args(["events", "--cmd-max", "4", "--interval", "1h"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut input = child.stdin.take().unwrap();
            let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
            let mut next =
                || -> Value { serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap() };
            assert_eq!(next()["type"], "hello");
            let snapshot = next();
            assert_eq!(snapshot["type"], "snapshot");
            let sessions = &snapshot["sessions"];
            assert_eq!(
                row(sessions, "old-live")["cmd"],
                short_cmd(),
                "host {host:?}"
            );
            assert_eq!(row(sessions, "old-dead")["cmd"], json!(["cmd", "old-…"]));

            // A change is reported with the same shortened `cmd`.
            fs::write(
                home.join(".babysit/sessions/old-live/note"),
                format!("note for {host:?}"),
            )
            .unwrap();
            use std::io::Write as _;
            writeln!(input, r#"{{"sync":1}}"#).unwrap();
            let changed = next();
            assert_eq!(changed["type"], "changed", "{changed}");
            assert_eq!(changed["session"]["id"], "old-live");
            assert_eq!(changed["session"]["cmd"], short_cmd(), "host {host:?}");
            assert_eq!(next(), json!({"type": "synced", "sync": 1}));
            drop(input);
            assert!(child.wait().unwrap().success());
        }
        live.kill().unwrap();
        live.wait().unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn events_recent_filters_the_snapshot_locally_and_over_host() {
    let serve = FakeServe::start("events", Fault::None);
    let root = serve.home.clone();
    blocking(move || {
        let _serve = &serve;
        let mut live = sample_home(&root);
        for host in [None, Some(HOST)] {
            let mut events = command(&root);
            if let Some(host) = host {
                events.args(["--host", host]);
            }
            let mut child = events
                .args(["events", "--recent", "1d", "--interval", "1h"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let input = child.stdin.take().unwrap();
            let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
            let mut next =
                || -> Value { serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap() };
            assert_eq!(next()["type"], "hello");
            let snapshot = next();
            assert_eq!(snapshot["type"], "snapshot");
            assert_eq!(sorted_ids(&snapshot["sessions"]), RECENT, "host {host:?}");
            drop(input);
            assert!(child.wait().unwrap().success());
        }
        live.kill().unwrap();
        live.wait().unwrap();
    })
    .await;
}
