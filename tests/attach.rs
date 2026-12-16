#![cfg(unix)]
//! Input written to an attach right after it starts must reach the session.
//!
//! A client writes the attach hello line and then its input as separate
//! frames. When the session is slow to read, both can arrive in one read of
//! the hello; the supervisor used to drop everything buffered past the line,
//! and clients and the SSH bridge sent input before the hello was read.

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const S_OUTPUT: u8 = 1;
const S_EXIT: u8 = 2;
const S_DETACHED: u8 = 3;
const S_OUTPUT_OFFSET: u8 = 4;
const S_READY: u8 = 5;
const S_ERROR: u8 = 6;
const C_INPUT: u8 = 1;

/// What a terminal is left with after a client cleaned up the modes the
/// wrapped program may have enabled (the first sequence: leave alt-screen).
const CLEANUP_START: &[u8] = b"\x1b[?1049l";

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_babysit")
}

/// A short root under /tmp, so the legacy per-session socket path fits the
/// Unix socket length limit and is bound.
fn temp_root(label: &str) -> PathBuf {
    let root = PathBuf::from(format!(
        "/tmp/bsa-{label}-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default() % 1_000_000_000,
    ));
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![tag];
    bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

fn read_frame(stream: &mut impl Read) -> std::io::Result<(u8, Vec<u8>)> {
    let mut header = [0u8; 5];
    stream.read_exact(&mut header)?;
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload)?;
    Ok((header[0], payload))
}

fn wait_for_path(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The supervisor keeps input that arrives in the same read as the hello.
#[test]
fn input_in_the_same_write_as_the_hello_reaches_the_session() {
    let root = temp_root("hello");
    let started = Command::new(bin())
        .env("HOME", &root)
        .args(["run", "-d", "--no-tty", "--json", "--", "cat"])
        .output()
        .unwrap();
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let id = serde_json::from_slice::<serde_json::Value>(&started.stdout).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let socket = root
        .join(".babysit/sessions")
        .join(&id)
        .join("control.sock");
    wait_for_path(&socket);

    let mut stream = UnixStream::connect(&socket).unwrap();
    let mut bytes =
        b"{\"op\":\"attach\",\"cols\":80,\"rows\":24,\"since\":0,\"protocol\":1}\n".to_vec();
    bytes.extend(frame(C_INPUT, b"marker-1234\n"));
    // One write: the supervisor's first read gets the hello and the input.
    stream.write_all(&bytes).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut output = Vec::new();
    while Instant::now() < deadline && !output.windows(11).any(|w| w == b"marker-1234") {
        match read_frame(&mut stream) {
            Ok((S_OUTPUT_OFFSET, payload)) => output.extend_from_slice(&payload[8..]),
            Ok(_) => {}
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(error) => panic!("attach stream failed: {error}"),
        }
    }
    drop(stream);
    let _ = Command::new(bin())
        .env("HOME", &root)
        .args(["kill", "-s", &id])
        .output();
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        output.windows(11).any(|w| w == b"marker-1234"),
        "input written with the hello never reached the session; output: {:?}",
        String::from_utf8_lossy(&output)
    );
}

/// What a fake supervisor saw on one attach connection.
struct Seen {
    hello: String,
    /// Bytes that arrived after the hello but before S_READY was sent.
    early: Vec<u8>,
    /// The first frame after S_READY.
    first: (u8, Vec<u8>),
}

/// A session directory without a real worker, whose control socket is served
/// by a fake supervisor that reads the hello byte by byte (so it never takes
/// more than the line), waits, reports any bytes sent before its S_READY,
/// then reads one frame and ends the attach with EXIT 0.
fn fake_session(root: &Path, id: &str) -> std::thread::JoinHandle<Seen> {
    let dir = root.join(".babysit/sessions").join(id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("meta.json"), r#"{"tty":false}"#).unwrap();
    let listener = UnixListener::bind(dir.join("control.sock")).unwrap();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut hello = Vec::new();
        let mut byte = [0u8; 1];
        while byte[0] != b'\n' {
            stream.read_exact(&mut byte).unwrap();
            hello.push(byte[0]);
        }
        // A slow supervisor: whatever the client sends now would have shared
        // the hello's read.
        std::thread::sleep(Duration::from_millis(300));
        stream.set_nonblocking(true).unwrap();
        let mut early = vec![0u8; 4096];
        let early = match stream.read(&mut early) {
            Ok(n) => early[..n].to_vec(),
            Err(error) if error.kind() == ErrorKind::WouldBlock => Vec::new(),
            Err(error) => panic!("{error}"),
        };
        stream.set_nonblocking(false).unwrap();
        stream.write_all(&frame(S_READY, &[])).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let first = if early.is_empty() {
            read_frame(&mut stream).unwrap()
        } else {
            (0, Vec::new())
        };
        stream.write_all(&frame(S_EXIT, &[0, 0, 0, 0, 0])).unwrap();
        Seen {
            hello: String::from_utf8(hello).unwrap(),
            early,
            first,
        }
    })
}

fn wait_child(child: &mut std::process::Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("attach did not finish");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// `babysit attach` sends no input until the session acknowledged the hello.
#[test]
fn attach_holds_input_until_the_session_is_ready() {
    let root = temp_root("client");
    let server = fake_session(&root, "fake");
    let mut child = Command::new(bin())
        .env("HOME", &root)
        .args(["attach", "-s", "fake", "--since", "0"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"ping\n").unwrap();
    stdin.flush().unwrap();
    let seen = server.join().unwrap();
    let status = wait_child(&mut child);
    drop(stdin);
    let _ = std::fs::remove_dir_all(&root);

    assert!(seen.hello.contains("\"op\":\"attach\""), "{}", seen.hello);
    assert!(
        seen.early.is_empty(),
        "input was sent before S_READY: {:?}",
        seen.early
    );
    assert_eq!(seen.first, (C_INPUT, b"ping\n".to_vec()));
    assert!(status.success(), "{status}");
}

/// A fake session that reads the hello and then either closes the connection
/// or keeps it open without ever acknowledging the attach.
fn silent_session(root: &Path, id: &str, close: bool) -> std::thread::JoinHandle<()> {
    let dir = root.join(".babysit/sessions").join(id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("meta.json"), r#"{"tty":false}"#).unwrap();
    let listener = UnixListener::bind(dir.join("control.sock")).unwrap();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut byte = [0u8; 1];
        while byte[0] != b'\n' {
            stream.read_exact(&mut byte).unwrap();
        }
        if !close {
            std::thread::sleep(Duration::from_secs(15));
        }
    })
}

/// An attach that cannot get its input to the session exits non-zero instead
/// of staying open.
#[test]
fn attach_fails_when_the_session_never_becomes_ready() {
    for close in [true, false] {
        let root = temp_root(if close { "closed" } else { "silent" });
        let _server = silent_session(&root, "fake", close);
        let started = Instant::now();
        let mut child = Command::new(bin())
            .env("HOME", &root)
            .args(["attach", "-s", "fake", "--since", "0"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"ping\n").unwrap();
        let status = wait_child(&mut child);
        let mut stderr = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        drop(stdin);
        let _ = std::fs::remove_dir_all(&root);
        assert!(!status.success(), "close={close}: {status}");
        let expected = if close {
            "closed the attach before it was ready"
        } else {
            "did not acknowledge the attach"
        };
        assert!(stderr.contains(expected), "close={close}: {stderr}");
        if close {
            assert!(started.elapsed() < Duration::from_secs(5));
        }
    }
}

/// The remote bridge reports readiness only after the session acknowledged
/// the hello, and forwards no input before that.
#[test]
fn remote_bridge_holds_input_until_the_session_is_ready() {
    let root = temp_root("bridge");
    let server = fake_session(&root, "fake");
    let mut child = Command::new(bin())
        .env("HOME", &root)
        .args(["__remote-bridge", "--session", "fake"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut bytes =
        b"{\"op\":\"attach\",\"cols\":80,\"rows\":24,\"since\":0,\"protocol\":1}\n".to_vec();
    bytes.extend(frame(C_INPUT, b"ping\n"));
    stdin.write_all(&bytes).unwrap();
    stdin.flush().unwrap();
    let seen = server.join().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    // The bridge's blocking stdin reader holds its runtime open until EOF.
    drop(stdin);
    let status = wait_child(&mut child);
    let mut out = Vec::new();
    stdout.read_to_end(&mut out).unwrap();
    let _ = std::fs::remove_dir_all(&root);

    assert!(
        seen.early.is_empty(),
        "the bridge forwarded input before S_READY: {:?}",
        seen.early
    );
    assert_eq!(seen.first, (C_INPUT, b"ping\n".to_vec()));
    let mut out = out.as_slice();
    assert_eq!(read_frame(&mut out).unwrap(), (S_READY, vec![0]));
    assert_eq!(read_frame(&mut out).unwrap(), (S_EXIT, vec![0, 0, 0, 0, 0]));
    assert!(status.success(), "{status}");
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// A session directory with `meta.json` (and `status.json`, if given) whose
/// control socket is served by `script`, run on the first connection.
fn scripted_session(
    root: &Path,
    id: &str,
    meta: &str,
    script: impl FnOnce(UnixStream) + Send + 'static,
) -> std::thread::JoinHandle<()> {
    let dir = root.join(".babysit/sessions").join(id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("meta.json"), meta).unwrap();
    let listener = UnixListener::bind(dir.join("control.sock")).unwrap();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        script(stream);
    })
}

/// Reads the request line byte by byte, so nothing after it is consumed.
fn read_line(stream: &mut UnixStream) -> String {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while byte[0] != b'\n' {
        stream.read_exact(&mut byte).unwrap();
        line.push(byte[0]);
    }
    String::from_utf8(line).unwrap()
}

fn exit_frame(signaled: bool, code: i32) -> Vec<u8> {
    let mut payload = vec![u8::from(signaled)];
    payload.extend_from_slice(&code.to_be_bytes());
    frame(S_EXIT, &payload)
}

/// When the worker has closed its end (after EXIT), a client write that fails
/// does not turn into an I/O error: the client still reads EXIT and returns
/// the command's exit code.
#[test]
fn a_failed_input_write_does_not_lose_the_exit_code() {
    let root = temp_root("wrfail");
    let server = scripted_session(&root, "fake", r#"{"tty":false}"#, |mut stream| {
        read_line(&mut stream);
        stream.write_all(&frame(S_READY, &[])).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(read_frame(&mut stream).unwrap().0, C_INPUT);
        // Stop reading: the client, which has input to send all the time,
        // fills the socket buffer and blocks in a write. Then end the attach
        // as the worker does, EXIT and close: that write fails with EPIPE
        // while EXIT waits unread.
        std::thread::sleep(Duration::from_millis(300));
        stream.write_all(&exit_frame(false, 7)).unwrap();
    });
    let mut child = Command::new(bin())
        .env("HOME", &root)
        .args(["attach", "-s", "fake", "--since", "0"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let pump = std::thread::spawn(move || while stdin.write_all(&[b'x'; 4096]).is_ok() {});
    let status = wait_child(&mut child);
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    server.join().unwrap();
    pump.join().unwrap();
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(status.code(), Some(7), "stderr: {stderr}");
}

/// Piped stdin is data: a doubled Ctrl-\, escape bytes and a trailing Ctrl-\
/// are forwarded unchanged, and on DETACHED piped stdout gets no terminal
/// cleanup sequences.
#[test]
fn a_piped_attach_forwards_input_unchanged_and_writes_no_terminal_codes() {
    const INPUT: &[u8] = b"a\x1c\x1cb\x1b[x\x1bc\x1c";
    let root = temp_root("piped");
    let (seen_tx, seen_rx) = std::sync::mpsc::channel();
    let server = scripted_session(&root, "fake", r#"{"tty":false}"#, move |mut stream| {
        read_line(&mut stream);
        stream.write_all(&frame(S_READY, &[])).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut seen = Vec::new();
        while seen.len() < INPUT.len() {
            match read_frame(&mut stream) {
                Ok((C_INPUT, payload)) => seen.extend_from_slice(&payload),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        let _ = stream.write_all(&frame(S_DETACHED, &[]));
        seen_tx.send(seen).unwrap();
    });
    let mut child = Command::new(bin())
        .env("HOME", &root)
        .args(["attach", "-s", "fake", "--since", "0"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(INPUT).unwrap();
    drop(stdin);
    let status = wait_child(&mut child);
    let mut stdout = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut stdout)
        .unwrap();
    server.join().unwrap();
    let seen = seen_rx.recv().unwrap();
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(seen, INPUT, "input forwarded: {seen:?}");
    assert!(stdout.is_empty(), "stdout got {stdout:?}");
    assert!(status.success(), "{status}");
}

/// A pty session running `babysit attach -s fake`: the client sees a real
/// terminal on stdin and stdout and enters raw mode. `after_ready` runs once
/// the fake session sent READY, with the client's pid. Returns the client's
/// exit code and everything it wrote to the terminal.
fn attach_in_pty(
    root: &Path,
    meta: &str,
    script: impl FnOnce(&mut UnixStream) + Send + 'static,
    after_ready: impl FnOnce(u32),
) -> (u32, Vec<u8>) {
    use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
    use std::sync::{Arc, Mutex};

    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let server = scripted_session(root, "fake", meta, move |mut stream| {
        read_line(&mut stream);
        stream.write_all(&frame(S_READY, &[])).unwrap();
        let _ = ready_tx.send(());
        script(&mut stream);
    });
    let pair = NativePtySystem::default()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut command = CommandBuilder::new(bin());
    command.args(["attach", "-s", "fake", "--since", "0"]);
    command.env("HOME", root);
    command.env_remove("BABYSIT_SESSION_ID");
    let mut child = pair.slave.spawn_command(command).unwrap();
    drop(pair.slave);
    let output = Arc::new(Mutex::new(Vec::new()));
    let mut reader = pair.master.try_clone_reader().unwrap();
    {
        let output = output.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                output.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
    }
    ready_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    after_ready(child.process_id().unwrap());
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("attach did not finish");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // Let the reader collect what the client wrote last.
    std::thread::sleep(Duration::from_millis(200));
    server.join().unwrap();
    let output = output.lock().unwrap().clone();
    (status.exit_code(), output)
}

/// A terminal attached to a `--no-tty` session shows its lines at column 0:
/// the bare `\n` of pipe output is shown as `\r\n` (raw mode turns the
/// terminal's own translation off). A normal exit writes no cleanup.
#[test]
fn a_terminal_attach_to_a_no_tty_session_shows_lines_at_column_zero() {
    let root = temp_root("notty");
    let (code, output) = attach_in_pty(
        &root,
        r#"{"tty":false}"#,
        |stream| {
            stream.write_all(&frame(S_OUTPUT, b"one\ntwo\n")).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            stream.write_all(&exit_frame(false, 0)).unwrap();
        },
        |_| {},
    );
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(code, 0, "{:?}", String::from_utf8_lossy(&output));
    assert!(
        contains(&output, b"one\r\ntwo\r\n"),
        "{:?}",
        String::from_utf8_lossy(&output)
    );
    assert!(!contains(&output, CLEANUP_START));
}

/// A tty session's output reaches the terminal unchanged.
#[test]
fn a_terminal_attach_to_a_tty_session_passes_output_through() {
    let root = temp_root("tty");
    let (code, output) = attach_in_pty(
        &root,
        r#"{"tty":true}"#,
        |stream| {
            stream.write_all(&frame(S_OUTPUT, b"one\ntwo\r\n")).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            stream.write_all(&exit_frame(false, 0)).unwrap();
        },
        |_| {},
    );
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(code, 0);
    assert!(
        contains(&output, b"one\ntwo\r\n"),
        "{:?}",
        String::from_utf8_lossy(&output)
    );
}

/// A command killed by a signal (`kill`, `--timeout`) never reset its
/// terminal modes; the client cleans up on a signaled EXIT.
#[test]
fn a_terminal_attach_cleans_up_after_a_killed_command() {
    let root = temp_root("killed");
    let (code, output) = attach_in_pty(
        &root,
        r#"{"tty":true}"#,
        |stream| {
            stream.write_all(&frame(S_OUTPUT, b"\x1b[?1049h")).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            stream.write_all(&exit_frame(true, 137)).unwrap();
        },
        |_| {},
    );
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(code, 137);
    assert!(
        contains(&output, CLEANUP_START),
        "{:?}",
        String::from_utf8_lossy(&output)
    );
}

/// SIGTERM and SIGHUP end the attach through the normal path: the terminal
/// is cleaned up and the exit code is the shell's 128 + signal.
#[test]
fn a_terminal_attach_cleans_up_on_sigterm_and_sighup() {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    for (signal, expected) in [(Signal::SIGTERM, 143), (Signal::SIGHUP, 129)] {
        let root = temp_root("signal");
        let (code, output) = attach_in_pty(
            &root,
            r#"{"tty":true}"#,
            |stream| {
                // Until the client goes away.
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                while read_frame(stream).is_ok() {}
            },
            |pid| {
                // The client registers its handlers before raw mode, right
                // after the hello; give it a moment past READY.
                std::thread::sleep(Duration::from_millis(300));
                kill(Pid::from_raw(pid as i32), signal).unwrap();
            },
        );
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(code, expected, "{signal}");
        assert!(
            contains(&output, CLEANUP_START),
            "{signal}: {:?}",
            String::from_utf8_lossy(&output)
        );
    }
}

/// A finished session's attach replays what a live attach would: at most the
/// last 1 MiB (the backlog), or the log from `--since`, and returns the
/// recorded exit code.
#[test]
fn a_finished_session_attach_replays_the_backlog_or_from_since() {
    const BACKLOG: usize = 1 << 20;
    let root = temp_root("finished");
    let dir = root.join(".babysit/sessions/done");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("meta.json"),
        r#"{"id":"done","cmd":["x"],"babysit_pid":1,"started_at":"2025-01-01T00:00:00Z","tty":true}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("status.json"),
        r#"{"state":"exited","child_pid":null,"exit_code":3,"last_change":"2025-01-01T00:00:00Z"}"#,
    )
    .unwrap();
    let log: Vec<u8> = (0..BACKLOG + BACKLOG / 2)
        .map(|i| b'a' + (i % 26) as u8)
        .collect();
    std::fs::write(dir.join("output.log"), &log).unwrap();

    let attach = |args: &[&str]| {
        Command::new(bin())
            .env("HOME", &root)
            .env_remove("BABYSIT_SESSION_ID")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let backlog = attach(&["attach", "-s", "done"]);
    let since = attach(&["attach", "-s", "done", "--since", "100"]);
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(backlog.status.code(), Some(3));
    assert_eq!(backlog.stdout.len(), BACKLOG);
    assert!(backlog.stdout == log[log.len() - BACKLOG..]);
    assert_eq!(since.status.code(), Some(3));
    assert!(since.stdout == log[100..]);
}

/// A session recorded as running whose supervisor is dead is reported as
/// such at once, instead of retrying the socket and failing with a generic
/// connection error.
#[test]
fn an_attach_to_a_session_whose_supervisor_died_says_so() {
    let root = temp_root("dead");
    let mut gone = Command::new("true").spawn().unwrap();
    let dead_pid = gone.id();
    gone.wait().unwrap();
    let dir = root.join(".babysit/sessions/dead");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("meta.json"),
        format!(
            r#"{{"id":"dead","cmd":["x"],"babysit_pid":{dead_pid},"started_at":"2025-01-01T00:00:00Z","tty":true}}"#
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("status.json"),
        r#"{"state":"running","child_pid":null,"exit_code":null,"last_change":"2025-01-01T00:00:00Z"}"#,
    )
    .unwrap();
    // Before, the client retried for 3 s and then failed with "could not
    // connect to session"; the message tells the two paths apart without
    // depending on timing.
    let output = Command::new(bin())
        .env("HOME", &root)
        .env_remove("BABYSIT_SESSION_ID")
        .args(["attach", "-s", "dead"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&root);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("supervisor is not running"), "{stderr}");
}

/// `babysit detach` reports a refusal or a missing response as an error
/// instead of printing success.
#[test]
fn detach_checks_the_response() {
    for reply in [Some(r#"{"ok":false,"error":"nope"}"#), None] {
        let root = temp_root("detach");
        let server = scripted_session(&root, "fake", r#"{"tty":true}"#, move |mut stream| {
            let request = read_line(&mut stream);
            assert!(request.contains("\"detach\""), "{request}");
            if let Some(reply) = reply {
                stream.write_all(format!("{reply}\n").as_bytes()).unwrap();
            }
        });
        let output = Command::new(bin())
            .env("HOME", &root)
            .env_remove("BABYSIT_SESSION_ID")
            .args(["detach", "-s", "fake"])
            .output()
            .unwrap();
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "reply {reply:?}: {stderr}");
        assert!(output.stdout.is_empty(), "reply {reply:?}");
        if reply.is_some() {
            assert!(stderr.contains("nope"), "{stderr}");
        }
    }
}

/// An error ending the attach after output was shown cleans up the terminal
/// like every other abnormal end: the program may have left modes on.
#[test]
fn a_terminal_attach_cleans_up_after_an_error() {
    let root = temp_root("error");
    let (code, output) = attach_in_pty(
        &root,
        r#"{"tty":true}"#,
        |stream| {
            stream.write_all(&frame(S_OUTPUT, b"\x1b[?1049h")).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            stream.write_all(&frame(S_ERROR, b"lagged")).unwrap();
        },
        |_| {},
    );
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(code, 1);
    let text = String::from_utf8_lossy(&output);
    assert!(text.contains("lagged"), "{text:?}");
    assert!(contains(&output, CLEANUP_START), "{text:?}");
}

/// A client that does not render to a terminal (piped stdout) leaves the
/// session's size alone: a terminal may be showing it. The client runs in a
/// session of its own (no controlling terminal) and the size is unusual, so
/// the runner's terminal cannot make the test pass.
#[test]
fn a_pipe_attach_does_not_resize_the_session() {
    let root = temp_root("size");
    let cli = |args: &[&str]| {
        Command::new(bin())
            .env("HOME", &root)
            .env_remove("BABYSIT_SESSION_ID")
            .args(args)
            .output()
            .unwrap()
    };
    let started = cli(&[
        "run",
        "-d",
        "--json",
        "--size",
        "123x45",
        "--",
        "sh",
        "-c",
        "read x; echo marker; sleep 30",
    ]);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let id = serde_json::from_slice::<serde_json::Value>(&started.stdout).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut attach = Command::new(bin());
    attach
        .env("HOME", &root)
        .args(["attach", "-s", &id, "--from-now"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut attach, || {
            nix::unistd::setsid()
                .map(drop)
                .map_err(std::io::Error::from)
        });
    }
    let mut attached = attach.spawn().unwrap();
    // The client forwards its piped stdin only once the session has read the
    // hello, so the marker the line triggers shows the hello was handled.
    let mut stdin = attached.stdin.take().unwrap();
    stdin.write_all(b"go\n").unwrap();
    let mut stdout = attached.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut seen = Vec::new();
        let mut buf = [0u8; 256];
        while !contains(&seen, b"marker") {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => seen.extend_from_slice(&buf[..n]),
            }
        }
        seen
    });
    let seen = reader.join().unwrap();
    assert!(contains(&seen, b"marker"), "{seen:?}");
    assert!(cli(&["detach", "-s", &id]).status.success());
    drop(stdin);
    let detached = wait_child(&mut attached);
    let shot = cli(&["screenshot", "-s", &id, "--format", "json"]);
    let _ = cli(&["kill", "-s", &id]);
    let _ = std::fs::remove_dir_all(&root);
    assert!(detached.success(), "{detached}");
    let shot: serde_json::Value = serde_json::from_slice(&shot.stdout).unwrap();
    assert_eq!(
        (shot["cols"].as_u64(), shot["rows"].as_u64()),
        (Some(123), Some(45))
    );
}
