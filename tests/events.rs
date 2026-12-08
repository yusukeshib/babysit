#![cfg(unix)]

use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

#[test]
fn events_sync_observes_registered_launch_and_removal() {
    let root = std::env::temp_dir().join(format!(
        "babysit-events-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap(),
    ));
    let command = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_babysit"));
        command.arg("--dir").arg(&root);
        command
    };
    let mut stream = command()
        .args(["events", "--interval", "1h"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = stream.stdin.take().unwrap();
    let mut lines = BufReader::new(stream.stdout.take().unwrap()).lines();
    let mut next = || -> Value { serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap() };
    assert_eq!(next()["type"], "hello");
    assert_eq!(
        next(),
        serde_json::json!({"type":"snapshot", "sessions":[]})
    );
    std::fs::create_dir_all(&root).unwrap();
    let launch = command()
        .args(["run", "-d", "--id", "sample", "--no-tty", "--json", "--cwd"])
        .arg(&root)
        .args([
            "--env",
            "SAMPLE=a=b",
            "--",
            "sh",
            "-c",
            "printf '%s' \"$SAMPLE\" > marker",
        ])
        .output()
        .unwrap();
    assert!(launch.status.success(), "{:?}", launch);
    writeln!(input, "{{\"sync\":1}}").unwrap();
    let changed = next();
    assert_eq!(changed["type"], "changed");
    assert_eq!(changed["session"]["id"], "sample");
    assert_eq!(next(), serde_json::json!({"type":"synced", "sync":1}));
    assert!(
        command()
            .args(["wait", "-s", "sample", "--timeout", "5s"])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(std::fs::read_to_string(root.join("marker")).unwrap(), "a=b");
    std::fs::remove_dir_all(&root).unwrap();
    writeln!(input, "{{\"sync\":2}}").unwrap();
    assert_eq!(next(), serde_json::json!({"type":"removed", "id":"sample"}));
    assert_eq!(next(), serde_json::json!({"type":"synced", "sync":2}));
    drop(input);
    assert!(stream.wait().unwrap().success());
}
