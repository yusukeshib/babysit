#![cfg(unix)]
//! The worker's I/O path seen from the CLI.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_babysit")
}

/// A short root under /tmp, so the per-session socket path fits the Unix
/// socket length limit.
fn temp_root(label: &str) -> PathBuf {
    let root = PathBuf::from(format!(
        "/tmp/bsio-{label}-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default() % 1_000_000_000,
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

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn start(root: &Path, args: &[&str]) -> String {
    let mut full = vec!["run", "-d", "--json"];
    full.extend(args);
    let started = cli(root, &full);
    assert!(started.status.success(), "{}", stderr(&started));
    serde_json::from_slice::<Value>(&started.stdout).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

fn session_dir(root: &Path, id: &str) -> PathBuf {
    root.join(".babysit").join("sessions").join(id)
}

fn wait_until(timeout: Duration, what: &str, mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !predicate() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_output(root: &Path, id: &str, text: &[u8]) {
    wait_until(Duration::from_secs(5), "the command's output", || {
        std::fs::read(session_dir(root, id).join("output.log"))
            .is_ok_and(|log| log.windows(text.len()).any(|w| w == text))
    });
}

/// Screenshots of a `--no-tty` session show each line at column 0, live and
/// after the session ended.
#[test]
fn no_tty_screenshots_render_lines_at_column_zero() {
    let root = temp_root("no-tty-shot");
    let live = start(
        &root,
        &[
            "--no-tty",
            "--",
            "sh",
            "-c",
            "printf 'a\\nb\\nc\\n'; exec sleep 30",
        ],
    );
    wait_for_output(&root, &live, b"c\n");
    let shot = cli(&root, &["screenshot", "-s", &live]);
    let _ = cli(&root, &["kill", "-s", &live]);
    assert_eq!(String::from_utf8_lossy(&shot.stdout).trim_end(), "a\nb\nc");

    let finished = start(&root, &["--no-tty", "--", "printf", "a\\nb\\nc\\n"]);
    let waited = cli(&root, &["wait", "-s", &finished]);
    assert!(waited.status.success(), "{}", stderr(&waited));
    // The worker is gone: the screenshot replays the log.
    wait_until(Duration::from_secs(5), "the worker to exit", || {
        !session_dir(&root, &finished).join("control.sock").exists()
    });
    let shot = cli(&root, &["screenshot", "-s", &finished]);
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(String::from_utf8_lossy(&shot.stdout).trim_end(), "a\nb\nc");
}
