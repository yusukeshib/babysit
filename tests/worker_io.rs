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

/// `send` ends the line with what a terminal sends for Enter in a PTY
/// session (CR) and with LF on plain pipes. The command prints the bytes it
/// read as hex; a raw-mode PTY does not translate the CR.
#[test]
fn send_ends_the_line_with_enter_in_a_pty_and_lf_on_pipes() {
    let root = temp_root("send-enter");
    let read_six = "echo ready; head -c 6 | od -An -tx1 | tr -s ' '";
    let pty = start(
        &root,
        &["--", "sh", "-c", &format!("stty raw -echo; {read_six}")],
    );
    let pipe = start(&root, &["--no-tty", "--", "sh", "-c", read_six]);
    for id in [&pty, &pipe] {
        wait_for_output(&root, id, b"ready");
        let sent = cli(&root, &["send", "-s", id, "hello"]);
        assert!(sent.status.success(), "{}", stderr(&sent));
    }
    wait_for_output(&root, &pty, b"68 65 6c 6c 6f 0d");
    wait_for_output(&root, &pipe, b"68 65 6c 6c 6f 0a");
    let _ = std::fs::remove_dir_all(&root);
}

/// The worker is the terminal of a PTY session: it answers a cursor position
/// query from its virtual screen, without an attached client. ConPTY (a
/// Windows program run from WSL) waits for this answer before any output.
#[test]
fn the_worker_answers_cursor_position_queries() {
    let root = temp_root("cpr");
    let id = start(
        &root,
        &[
            "--",
            "sh",
            "-c",
            "stty -icanon -echo; printf 'ab\\033[6n'; head -c 6 | od -An -tx1 | tr -s ' '",
        ],
    );
    // ESC [ 1 ; 3 R: row 1, column 3 (after "ab").
    wait_for_output(&root, &id, b"1b 5b 31 3b 33 52");
    let _ = std::fs::remove_dir_all(&root);
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stdout)))
}

/// `send --key` writes once: a repeat of the key reports the first send as a
/// duplicate and writes nothing.
#[test]
fn send_with_a_repeated_key_writes_once() {
    let root = temp_root("send-key");
    let id = start(&root, &["--no-tty", "--", "cat"]);
    let first = cli(
        &root,
        &["send", "-s", &id, "--key", "k1", "--json", "hello"],
    );
    assert!(first.status.success(), "{}", stderr(&first));
    let again = cli(
        &root,
        &["send", "-s", &id, "--key", "k1", "--json", "hello"],
    );
    assert!(again.status.success(), "{}", stderr(&again));
    let plain = cli(&root, &["send", "-s", &id, "--key", "k1", "hello"]);
    assert!(plain.status.success(), "{}", stderr(&plain));
    let other = cli(&root, &["send", "-s", &id, "--key", "k2", "world"]);
    assert!(other.status.success(), "{}", stderr(&other));
    wait_for_output(&root, &id, b"world\n");
    let log = std::fs::read(session_dir(&root, &id).join("output.log")).unwrap();
    let _ = cli(&root, &["kill", "-s", &id]);
    let _ = std::fs::remove_dir_all(&root);

    assert_eq!(String::from_utf8_lossy(&log), "hello\nworld\n");
    let (first, again) = (json(&first), json(&again));
    assert_eq!(first["duplicate"], false, "{first}");
    assert_eq!(again["duplicate"], true, "{again}");
    assert_eq!(first["sent"], 6);
    assert_eq!(again["sent"], first["sent"]);
    assert_eq!(again["offset"], first["offset"]);
    assert!(plain.stdout.is_empty());
    assert!(
        stderr(&plain).contains("duplicate key `k1`"),
        "{}",
        stderr(&plain)
    );
    assert!(other.stdout.is_empty() && other.stderr.is_empty());
}

/// A keyed send that times out after its input was handed over is recorded
/// as failed: a request with the key sent meanwhile waits for it and gets the
/// same failure as a duplicate, without writing.
#[test]
fn a_keyed_send_in_flight_is_shared_with_its_duplicate() {
    let root = temp_root("send-key-stalled");
    let id = start(&root, &["--no-tty", "--", "sleep", "30"]);
    let text = "x".repeat(100 * 1024);
    let send = |delay: u64| {
        let (root, id, text) = (root.clone(), id.clone(), text.clone());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(delay));
            cli(&root, &["send", "-s", &id, "--key", "k", "--json", &text])
        })
    };
    let first = send(0);
    let second = send(500);
    let (first, second) = (first.join().unwrap(), second.join().unwrap());
    let later = cli(&root, &["send", "-s", &id, "--key", "k", "y"]);
    let _ = cli(&root, &["kill", "-s", &id]);
    let _ = std::fs::remove_dir_all(&root);

    assert!(!first.status.success() && !second.status.success());
    let (first_json, second_json) = (json(&first), json(&second));
    assert_eq!(first_json["duplicate"], false, "{first_json}");
    assert_eq!(second_json["duplicate"], true, "{second_json}");
    assert_eq!(first_json["written"], "maybe", "{first_json}");
    assert_eq!(second_json["written"], "maybe", "{second_json}");
    assert!(
        first_json["error"].as_str().unwrap().contains("timed out"),
        "{first_json}"
    );
    assert_eq!(first_json["error"], second_json["error"]);
    assert!(
        stderr(&first).contains("may have been written"),
        "{}",
        stderr(&first)
    );
    assert!(!later.status.success());
    assert!(
        stderr(&later).contains("duplicate key `k`"),
        "{}",
        stderr(&later)
    );
}

/// A keyed send that wrote nothing prints `{error, written: "none"}` and is
/// not recorded, so the same key is tried again; so does a send to a session
/// that does not exist.
#[test]
fn a_keyed_send_that_wrote_nothing_reports_it_as_json() {
    let root = temp_root("send-key-closed");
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
    let send = || cli(&root, &["send", "-s", &id, "--key", "k", "--json", "hello"]);
    let (first, retry) = (send(), send());
    let missing = cli(
        &root,
        &["send", "-s", "nosuch", "--key", "k", "--json", "x"],
    );
    let _ = cli(&root, &["kill", "-s", &id]);
    let _ = std::fs::remove_dir_all(&root);
    for output in [&first, &retry, &missing] {
        assert_eq!(output.status.code(), Some(1), "{}", stderr(output));
        let value = json(output);
        assert_eq!(value["written"], "none", "{value}");
        assert!(value.get("duplicate").is_none(), "{value}");
        assert!(value["error"].is_string(), "{value}");
    }
    assert!(
        json(&retry)["error"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("broken pipe")
    );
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
