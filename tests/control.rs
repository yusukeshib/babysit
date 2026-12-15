#![cfg(unix)]
//! The control plane and the CLI entry: bounded requests to a worker that
//! does not answer, the `babysit -- cmd` shorthand, argument encoding, and
//! what the worker's children inherit.

use serde_json::Value;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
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

fn start(root: &Path, args: &[&str]) -> String {
    let mut full = vec!["run", "-d", "--json"];
    full.extend(args);
    let started = cli(root, &full);
    assert!(started.status.success(), "{}", stderr(&started));
    let json: Value = serde_json::from_slice(&started.stdout).unwrap();
    json["id"].as_str().unwrap().to_string()
}

fn worker_pid(root: &Path, id: &str) -> i32 {
    let meta = std::fs::read(root.join(".babysit/sessions").join(id).join("meta.json")).unwrap();
    let meta: Value = serde_json::from_slice(&meta).unwrap();
    meta["babysit_pid"].as_i64().unwrap() as i32
}

/// Resumes a stopped worker when the test ends, also on a failed assertion.
struct Stopped(i32);

impl Drop for Stopped {
    fn drop(&mut self) {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(self.0),
            nix::sys::signal::Signal::SIGCONT,
        );
    }
}

/// A worker that is alive but does not answer (stopped here) never hangs
/// the client: `status` falls back to the state on disk, and `expect
/// --screen` keeps to its own timeout.
#[test]
fn a_stopped_worker_does_not_hang_one_shot_requests() {
    let root = temp_root("stopped-worker");
    let id = start(&root, &["--", "sleep", "60"]);
    let pid = worker_pid(&root, &id);
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGSTOP,
    )
    .unwrap();
    let stopped = Stopped(pid);

    let started = Instant::now();
    let expect = cli(
        &root,
        &["expect", "--screen", "-s", &id, "--timeout", "1s", "zzz"],
    );
    assert_eq!(expect.status.code(), Some(124), "{}", stderr(&expect));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );

    let started = Instant::now();
    let status = cli(&root, &["status", "-s", &id, "--json"]);
    assert!(status.status.success(), "{}", stderr(&status));
    let json: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(json["status"]["state"], "running");
    assert!(json["status"]["screen_seq"].is_null(), "the disk fallback");
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );

    drop(stopped);
    let killed = cli(&root, &["kill", "-s", &id]);
    assert!(killed.status.success(), "{}", stderr(&killed));
    std::fs::remove_dir_all(root).unwrap();
}

/// `babysit -- cmd` is `babysit run -- cmd`: piped stdin makes a foreground
/// run use pipes in both forms.
#[test]
fn the_shorthand_runs_like_run() {
    let root = temp_root("shorthand");
    for form in [&["--"][..], &["run", "--"]] {
        let mut args = form.to_vec();
        args.extend(["sh", "-c", "test -t 0 && echo tty || echo pipe"]);
        let mut child = command(&root)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"\n").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{form:?}: {}", stderr(&output));
        // After the banner, which shows the command.
        let stdout = String::from_utf8_lossy(&output.stdout);
        let answer = stdout.lines().map(str::trim).next_back();
        assert_eq!(answer, Some("pipe"), "{form:?}: {stdout}");
    }
    let empty = cli(&root, &["--"]);
    assert_eq!(empty.status.code(), Some(2), "{}", stderr(&empty));
    std::fs::remove_dir_all(root).unwrap();
}

/// An argument that is not UTF-8 is a usage error, not a panic.
#[test]
fn a_non_utf8_argument_is_a_usage_error() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let root = temp_root("non-utf8");
    let output = command(&root)
        .args([OsStr::new("run"), OsStr::new("-d"), OsStr::new("--")])
        .arg(OsStr::from_bytes(b"printf"))
        .arg(OsStr::from_bytes(b"a\xffb"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stderr(&output).contains("UTF-8"), "{}", stderr(&output));
    assert!(!stderr(&output).contains("panicked"), "{}", stderr(&output));
    std::fs::remove_dir_all(root).unwrap();
}

/// The `--env` values travel to the worker in a private variable that no
/// process the worker starts sees, including a `--view-cmd` formatter.
#[test]
fn a_view_command_does_not_see_the_worker_environment() {
    let root = temp_root("view-env");
    let id = start(
        &root,
        &[
            "--env",
            "SECRET_FOR_TEST=x",
            "--view-cmd",
            "env",
            "--",
            "sleep",
            "30",
        ],
    );
    let mut attach = command(&root)
        .args(["attach", "-s", &id])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // `env` prints and exits, which detaches the client. Read on a thread,
    // so that a client that never ends fails the test instead of hanging it.
    let mut stdout = attach.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = tx.send(stdout.read_to_string(&mut text).map(|_| text));
    });
    let text = rx.recv_timeout(Duration::from_secs(20));
    if text.is_err() {
        let _ = attach.kill();
    }
    let _ = attach.wait();
    let killed = cli(&root, &["kill", "-s", &id]);
    let text = text
        .expect("the attach ends when the formatter exits")
        .unwrap();
    assert!(text.contains("PATH="), "the formatter ran: {text}");
    assert!(!text.contains("BABYSIT_WORKER_ENV"), "{text}");
    assert!(!text.contains("SECRET_FOR_TEST"), "{text}");
    assert!(killed.status.success(), "{}", stderr(&killed));
    std::fs::remove_dir_all(root).unwrap();
}

/// A pipe whose ends are close-on-exec, so that children other tests start
/// at the same time do not inherit them. (`pipe2` does not exist on macOS;
/// the short window before the flag is set is acceptable in a test.)
fn cloexec_pipe() -> (std::os::fd::OwnedFd, std::os::fd::OwnedFd) {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    let (read, write) = nix::unistd::pipe().unwrap();
    for fd in [&read, &write] {
        fcntl(fd.as_raw_fd(), FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).unwrap();
    }
    (read, write)
}

/// Give only `command` the descriptor `raw`, as fd 3 without close-on-exec,
/// as a careless parent leaves it.
fn inherit_as_fd3(command: &mut Command, raw: std::os::fd::RawFd) {
    // SAFETY: dup2 and fcntl are async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            if nix::libc::dup2(raw, 3) < 0 || nix::libc::fcntl(3, nix::libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Read the pipe to its end on a thread: `Ok(0)` once every write end is
/// closed, a timeout if some process still holds one.
fn read_to_eof(
    read: std::os::fd::OwnedFd,
) -> Result<std::io::Result<usize>, std::sync::mpsc::RecvTimeoutError> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut file = std::fs::File::from(read);
        let mut buf = Vec::new();
        let _ = tx.send(file.read_to_end(&mut buf).map(|_| buf.len()));
    });
    rx.recv_timeout(Duration::from_secs(5))
}

/// A descriptor the caller hands down without close-on-exec is not kept by
/// the long-lived worker or its command, so the caller sees EOF on its pipe
/// as soon as `run -d` returns.
#[test]
fn the_worker_does_not_keep_inherited_descriptors() {
    let root = temp_root("stray-fd");
    for tty in [true, false] {
        let (read, write) = cloexec_pipe();
        let mut args = vec!["run", "-d"];
        if !tty {
            args.push("--no-tty");
        }
        args.extend(["--", "sleep", "30"]);
        let mut run = command(&root);
        run.args(&args).stdout(Stdio::null()).stderr(Stdio::null());
        inherit_as_fd3(&mut run, write.as_raw_fd());
        let status = run.status().unwrap();
        assert!(status.success());
        drop(write);
        let read = read_to_eof(read);
        assert!(
            matches!(read, Ok(Ok(0))),
            "the pipe stayed open (tty={tty}): {read:?}"
        );
    }
    for entry in std::fs::read_dir(root.join(".babysit/sessions")).unwrap() {
        let id = entry.unwrap().file_name();
        let _ = cli(&root, &["kill", "-s", id.to_str().unwrap()]);
    }
    std::fs::remove_dir_all(root).unwrap();
}

/// The worker itself closes what it inherited when it starts, also when the
/// process that started it passed the descriptor on (as `run` does on
/// macOS and on Linux before 5.11): neither the worker nor its command keeps
/// the caller's pipe open.
#[test]
fn a_worker_closes_inherited_descriptors_at_startup() {
    let root = temp_root("worker-fd");
    let state = root.join(".babysit");
    for tty in [true, false] {
        let id = format!("fd-{tty}");
        let (read, write) = cloexec_pipe();
        // The worker invocation that `run` makes, started directly.
        let mut worker = command(&root);
        worker
            .arg("run")
            .arg(format!("--detached-id={id}"))
            .arg(format!("--root={}", state.display()));
        if !tty {
            worker.arg("--no-tty");
        }
        worker
            .args(["--", "sleep", "30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        inherit_as_fd3(&mut worker, write.as_raw_fd());
        let mut worker = worker.spawn().unwrap();
        drop(write);
        let read = read_to_eof(read);
        // Stop the session once it is registered, then reap the worker.
        let meta = state.join("sessions").join(&id).join("meta.json");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !meta.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let killed = cli(&root, &["kill", "-s", &id]);
        if !killed.status.success() {
            let _ = worker.kill();
        }
        let _ = worker.wait();
        assert!(
            matches!(read, Ok(Ok(0))),
            "the pipe stayed open (tty={tty}): {read:?}"
        );
        assert!(killed.status.success(), "{}", stderr(&killed));
    }
    std::fs::remove_dir_all(root).unwrap();
}
