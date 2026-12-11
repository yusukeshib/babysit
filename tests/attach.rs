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

const S_EXIT: u8 = 2;
const S_OUTPUT_OFFSET: u8 = 4;
const S_READY: u8 = 5;
const C_INPUT: u8 = 1;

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
