#![cfg(unix)]
//! The worker's I/O path seen from the CLI: input that cannot be delivered is
//! reported, pipe output renders like terminal output, and a client that never
//! sends a request does not hold a connection.

use serde_json::Value;
use std::io::Read;
use std::os::unix::net::UnixStream;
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

/// `send` to a command that closed its stdin fails with the reason instead
/// of reporting the text as sent.
#[test]
fn send_reports_input_the_command_cannot_take() {
    let root = temp_root("send-closed");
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
    wait_for_output(&root, &id, b"ready");
    let sent = cli(&root, &["send", "-s", &id, "hello"]);
    let _ = cli(&root, &["kill", "-s", &id]);
    let _ = std::fs::remove_dir_all(&root);
    assert!(!sent.status.success(), "send reported success");
    assert!(
        stderr(&sent).to_lowercase().contains("broken pipe"),
        "{}",
        stderr(&sent)
    );
}

/// `send` to a command that does not read its input gives up after a few
/// seconds with an error, and the session keeps answering meanwhile.
#[test]
fn send_to_a_command_that_does_not_read_times_out() {
    let root = temp_root("send-stalled");
    let id = start(&root, &["--no-tty", "--", "sleep", "30"]);
    // More than a pipe buffer holds (64 KiB), and less than Linux allows for
    // one argument (128 KiB).
    let text = "x".repeat(100 * 1024);
    let sender = {
        let root = root.clone();
        let id = id.clone();
        std::thread::spawn(move || {
            let started = Instant::now();
            (cli(&root, &["send", "-s", &id, &text]), started.elapsed())
        })
    };
    std::thread::sleep(Duration::from_millis(500));
    let status = cli(&root, &["status", "-s", &id, "--json"]);
    assert!(status.status.success(), "{}", stderr(&status));
    let (sent, elapsed) = sender.join().unwrap();
    let _ = cli(&root, &["kill", "-s", &id]);
    let _ = std::fs::remove_dir_all(&root);
    assert!(!sent.status.success(), "send reported success");
    assert!(stderr(&sent).contains("timed out"), "{}", stderr(&sent));
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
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

/// A connection that never sends its request line is closed by the worker
/// instead of holding a descriptor for the session's lifetime.
#[test]
fn a_connection_without_a_request_is_closed() {
    let root = temp_root("idle-conn");
    let id = start(&root, &["--", "sleep", "30"]);
    let socket = session_dir(&root, &id).join("control.sock");
    wait_until(Duration::from_secs(5), "the control socket", || {
        socket.exists()
    });
    let mut stream = UnixStream::connect(&socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let started = Instant::now();
    let mut buf = [0u8; 1];
    let read = stream.read(&mut buf);
    let elapsed = started.elapsed();
    let _ = cli(&root, &["kill", "-s", &id]);
    let _ = std::fs::remove_dir_all(&root);
    assert!(matches!(read, Ok(0)), "{read:?}");
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
}
