#![cfg(unix)]
//! Session state on disk: permissions, worker liveness and pruning.

use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_babysit")
}

fn temp_root(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "babysit-state-{label}-{}-{}",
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
        .env_remove("BABYSIT_SESSION_ID")
        .env_remove("BABYSIT_NAMESPACE");
    command
}

fn cli(root: &Path, args: &[&str]) -> Output {
    command(root).args(args).output().unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "invalid JSON ({error}): stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            stderr(output),
        )
    })
}

fn state_root(root: &Path) -> PathBuf {
    root.join(".babysit")
}

fn session_dir(root: &Path, id: &str) -> PathBuf {
    state_root(root).join("sessions").join(id)
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn wait_until(timeout: Duration, what: &str, mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !predicate() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Register session `id` by hand: its worker is `pid`, started at `start`
/// (if recorded), and it is in `state`.
fn write_session(root: &Path, id: &str, pid: u32, start: Option<u64>, state: &str) {
    let dir = session_dir(root, id);
    std::fs::create_dir_all(&dir).unwrap();
    let mut meta = serde_json::json!({
        "id": id,
        "cmd": ["x"],
        "babysit_pid": pid,
        "started_at": "2025-01-01T00:00:00Z",
    });
    if let Some(start) = start {
        meta["babysit_start"] = start.into();
    }
    std::fs::write(dir.join("meta.json"), meta.to_string()).unwrap();
    let exit_code = if state == "exited" {
        Value::from(0)
    } else {
        Value::Null
    };
    let status = serde_json::json!({
        "state": state,
        "child_pid": null,
        "exit_code": exit_code,
        "last_change": "2025-01-01T00:00:00Z",
    });
    std::fs::write(dir.join("status.json"), status.to_string()).unwrap();
}

/// With a permissive umask, the state root, `sessions/`, the session
/// directory and every session file are still private (the activity the
/// command reports included), and an existing root that others can read is
/// tightened.
#[test]
fn session_state_is_private_whatever_the_umask() {
    let root = temp_root("private");
    std::fs::create_dir_all(state_root(&root)).unwrap();
    std::fs::set_permissions(state_root(&root), std::fs::Permissions::from_mode(0o755)).unwrap();
    let launched = Command::new("sh")
        .arg("-c")
        .arg(r#"umask 000; exec "$0" run -d --json --title secret -- "$0" activity busy"#)
        .arg(bin())
        .env("HOME", &root)
        .env_remove("BABYSIT_SESSION_ID")
        .env_remove("BABYSIT_NAMESPACE")
        .output()
        .unwrap();
    assert!(launched.status.success(), "{}", stderr(&launched));
    let id = json(&launched)["id"].as_str().unwrap().to_string();
    let waited = cli(&root, &["wait", "-s", &id, "--timeout", "10s"]);
    assert_eq!(waited.status.code(), Some(0), "{}", stderr(&waited));
    let dir = session_dir(&root, &id);
    let pid = serde_json::from_slice::<Value>(&std::fs::read(dir.join("meta.json")).unwrap())
        .unwrap()["babysit_pid"]
        .as_u64()
        .unwrap() as u32;
    wait_until(Duration::from_secs(10), "the worker to exit", || {
        !babysit::session::is_pid_alive(pid)
    });

    assert_eq!(mode(&state_root(&root)), 0o700);
    assert_eq!(mode(&state_root(&root).join("sessions")), 0o700);
    assert_eq!(mode(&dir), 0o700);
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        if entry.file_type().unwrap().is_file() {
            assert_eq!(mode(&entry.path()), 0o600, "{name}");
        }
        names.push(name);
    }
    for name in [
        "meta.json",
        "status.json",
        "output.log",
        "output.timestamps.jsonl",
        "title",
        "activity",
    ] {
        assert!(names.iter().any(|n| n == name), "{name} in {names:?}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// A pid reused by an unrelated process (here the test itself) does not
/// keep a session alive once the worker's start time is recorded: `wait`
/// reports the dead worker, `list` shows `dead`, and `prune` removes it.
/// Without a recorded start time the pid alone still decides.
#[test]
fn a_reused_worker_pid_does_not_keep_a_session_alive() {
    let root = temp_root("pid-reuse");
    let pid = std::process::id();
    let Some(start) = babysit::session::process_start_time(pid) else {
        // No start time source on this platform.
        return;
    };
    write_session(&root, "reused", pid, Some(start + 1), "running");
    write_session(&root, "same", pid, Some(start), "running");
    write_session(&root, "legacy", pid, None, "running");

    let waited = cli(&root, &["wait", "-s", "reused", "--timeout", "10s"]);
    assert_eq!(waited.status.code(), Some(137), "{}", stderr(&waited));
    for id in ["same", "legacy"] {
        let waited = cli(&root, &["wait", "-s", id, "--timeout", "300ms"]);
        assert_eq!(waited.status.code(), Some(124), "{id}: {}", stderr(&waited));
    }

    let listed = json(&cli(&root, &["list", "--json"]));
    let status = |id: &str| {
        listed
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == id)
            .unwrap()["status"]
            .clone()
    };
    assert_eq!(status("reused"), "dead");
    assert_eq!(status("same"), "running");
    assert_eq!(status("legacy"), "running");

    let pruned = cli(&root, &["prune"]);
    assert!(pruned.status.success(), "{}", stderr(&pruned));
    assert!(!session_dir(&root, "reused").exists());
    assert!(session_dir(&root, "same").exists());
    assert!(session_dir(&root, "legacy").exists());
    let _ = std::fs::remove_dir_all(&root);
}

/// `prune` removes the files `put` received for the sessions it deletes,
/// and only theirs.
#[test]
fn prune_removes_the_uploads_of_pruned_sessions() {
    let root = temp_root("prune-uploads");
    write_session(&root, "done", 1, None, "exited");
    let uploads = state_root(&root).join("uploads");
    std::fs::create_dir_all(uploads.join("done")).unwrap();
    std::fs::write(uploads.join("done").join("a.txt"), b"a").unwrap();
    std::fs::create_dir_all(uploads.join("other")).unwrap();

    let dry = cli(&root, &["prune", "--dry-run"]);
    assert!(dry.status.success(), "{}", stderr(&dry));
    assert!(uploads.join("done").exists());

    let pruned = cli(&root, &["prune", "--json"]);
    assert!(pruned.status.success(), "{}", stderr(&pruned));
    assert_eq!(json(&pruned)[0]["deleted"], true);
    assert!(!session_dir(&root, "done").exists());
    assert!(!uploads.join("done").exists());
    assert!(uploads.join("other").exists());
    let _ = std::fs::remove_dir_all(&root);
}
