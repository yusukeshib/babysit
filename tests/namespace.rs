#![cfg(unix)]

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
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

fn cli_env(root: &Path, namespace: Option<&str>, args: &[&str]) -> Output {
    let mut command = Command::new(bin());
    command
        .env("HOME", root)
        .env_remove("BABYSIT_NAMESPACE")
        .env_remove("BABYSIT_SESSION_ID")
        .args(args);
    if let Some(namespace) = namespace {
        command.env("BABYSIT_NAMESPACE", namespace);
    }
    command.output().unwrap()
}

fn cli(root: &Path, args: &[&str]) -> Output {
    cli_env(root, None, args)
}

fn json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn start(root: &Path, namespace: Option<&str>, extra: &[&str], cmd: &[&str]) -> String {
    let mut args = vec!["run", "-d", "--json", "--no-tty"];
    args.extend(extra);
    args.push("--");
    args.extend(cmd);
    json(&cli_env(root, namespace, &args))["id"]
        .as_str()
        .unwrap()
        .to_string()
}

fn ids(root: &Path, filter: &[&str]) -> Vec<String> {
    let mut args = vec!["list", "--json"];
    args.extend(filter);
    let mut ids: Vec<String> = json(&cli(root, &args))
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !predicate() {
        assert!(Instant::now() < deadline, "condition timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn namespaces_filter_list_kill_and_prune() {
    let root = temp_root("namespace");
    let a = start(
        &root,
        None,
        &["--id", "a", "--namespace", "pi/a"],
        &["sleep", "30"],
    );
    let b = start(&root, Some("pi/b"), &["--id", "b"], &["sleep", "30"]);
    let plain = start(&root, None, &["--id", "plain"], &["sleep", "30"]);

    // A session started inside a namespaced session inherits its namespace.
    let nested_out = root.join("nested.json");
    let script = format!(
        "{} run -d --json --no-tty --id nested -- sleep 30 > {}",
        bin(),
        nested_out.display()
    );
    start(
        &root,
        None,
        &["--namespace", "pi/a"],
        &["sh", "-c", &script],
    );
    wait_until(Duration::from_secs(5), || {
        nested_out.metadata().is_ok_and(|m| m.len() > 0)
    });

    let listed = json(&cli(&root, &["list", "--json", "--namespace", "pi/a"]));
    let nested = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "nested")
        .expect("nested session inherits pi/a");
    assert_eq!(nested["namespace"], "pi/a");
    assert!(ids(&root, &["--namespace", "pi/a"]).contains(&a));
    assert!(!ids(&root, &["--namespace", "pi/a"]).contains(&b));
    assert_eq!(
        ids(&root, &["--namespace", "pi/b"]),
        std::slice::from_ref(&b)
    );
    let prefixed = ids(&root, &["--namespace-prefix", "pi/"]);
    assert!(prefixed.contains(&b) && !prefixed.contains(&plain));
    assert!(ids(&root, &[]).contains(&plain));

    // Invalid and conflicting selectors are rejected.
    assert!(!cli(&root, &["list", "--namespace", "a b"]).status.success());
    assert!(
        !cli(&root, &["kill", "-s", "a", "--namespace", "pi/a"])
            .status
            .success()
    );
    assert!(
        !cli(
            &root,
            &["list", "--namespace", "x", "--namespace-prefix", "y"]
        )
        .status
        .success()
    );

    // Kill by namespace touches only that namespace.
    let killed = json(&cli(&root, &["kill", "--namespace", "pi/a", "--json"]));
    assert!(killed.as_array().unwrap().len() >= 2);
    let state = |id: &str| {
        json(&cli(&root, &["status", "-s", id, "--json"]))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };
    wait_until(Duration::from_secs(5), || {
        state(&a) == "killed" && state("nested") == "killed"
    });
    assert_eq!(state(&b), "running");
    assert_eq!(state(&plain), "running");

    // Prune respects the namespace and --older-than.
    let pruned = json(&cli(
        &root,
        &[
            "prune",
            "--namespace",
            "pi/a",
            "--older-than",
            "1h",
            "--json",
        ],
    ));
    assert_eq!(pruned, serde_json::json!([]));
    cli(&root, &["prune", "--namespace", "pi/a", "--json"]);
    assert!(ids(&root, &["--namespace", "pi/a"]).is_empty());

    cli(&root, &["kill", "--namespace-prefix", "pi/"]);
    cli(&root, &["kill", "-s", &plain]);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn kill_namespace_skips_the_calling_session() {
    let root = temp_root("namespace-self");
    let own = start(&root, None, &["--namespace", "ns"], &["sleep", "30"]);
    let other = start(&root, None, &["--namespace", "ns"], &["sleep", "30"]);
    // As if run from inside `own` (sessions export their id).
    let output = Command::new(bin())
        .env("HOME", &root)
        .env("BABYSIT_SESSION_ID", &own)
        .env_remove("BABYSIT_NAMESPACE")
        .args(["kill", "--namespace", "ns", "--json"])
        .output()
        .unwrap();
    let results = json(&output);
    let result = |id: &str| {
        results
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("{id} missing from {results}"))
            .clone()
    };
    assert_eq!(result(&own)["skipped"], "self");
    assert!(result(&other).get("result").is_some(), "{results}");
    let state = |id: &str| {
        json(&cli(&root, &["status", "-s", id, "--json"]))["status"]["state"]
            .as_str()
            .unwrap()
            .to_string()
    };
    wait_until(Duration::from_secs(5), || state(&other) == "killed");
    assert_eq!(state(&own), "running");
    cli(&root, &["kill", "-s", &own]);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn prune_reports_and_fails_on_a_session_it_could_not_delete() {
    use std::os::unix::fs::PermissionsExt;
    let root = temp_root("prune-fail");
    let stuck = start(&root, None, &[], &["true"]);
    let gone = start(&root, None, &[], &["true"]);
    for id in [&stuck, &gone] {
        wait_until(Duration::from_secs(5), || {
            cli(&root, &["wait", "-s", id]).status.code() == Some(0)
        });
    }
    // A directory whose entries cannot be removed.
    let locked = root.join(".babysit/sessions").join(&stuck).join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::write(locked.join("file"), b"x").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();

    let output = cli(&root, &["prune", "--json"]);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!output.status.success(), "a failed removal must fail prune");
    let results: Value = serde_json::from_slice(&output.stdout).unwrap();
    let row = |id: &str| {
        results
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("{id} missing from {results}"))
            .clone()
    };
    assert_eq!(row(&gone)["deleted"], true);
    assert_eq!(row(&stuck)["deleted"], false);
    assert!(row(&stuck)["error"].as_str().is_some_and(|e| !e.is_empty()));
    std::fs::remove_dir_all(root).unwrap();
}
