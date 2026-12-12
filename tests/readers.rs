#![cfg(unix)]

//! Readers that work from a session's files: `log`, `expect`, `status`,
//! `list` and `screenshot`, against sessions whose files the test writes
//! directly (a dead worker, a "live" one owned by a sleeping process) or
//! against real detached sessions.

use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_babysit")
}

fn temp_root(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "babysit-readers-{label}-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
    ));
    fs::create_dir_all(&root).unwrap();
    root
}

fn command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(bin());
    command
        .env("HOME", root)
        .env_remove("BABYSIT_NAMESPACE")
        .env_remove("BABYSIT_SESSION_ID")
        .args(args)
        .stdin(Stdio::null());
    command
}

fn cli(root: &Path, args: &[&str]) -> Output {
    command(root, args).output().unwrap()
}

fn json_of(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn session_dir(root: &Path, id: &str) -> PathBuf {
    root.join(".babysit/sessions").join(id)
}

/// Write a session's meta and status as a worker with pid `owner` would.
fn write_session(root: &Path, id: &str, owner: u32, state: &str, log: &[u8]) {
    let dir = session_dir(root, id);
    fs::create_dir_all(&dir).unwrap();
    let meta = json!({
        "id": id,
        "cmd": ["cmd", id],
        "babysit_pid": owner,
        "started_at": chrono::Utc::now(),
        "tty": true,
    });
    fs::write(dir.join("meta.json"), meta.to_string()).unwrap();
    set_state(root, id, state);
    fs::write(dir.join("output.log"), log).unwrap();
}

fn set_state(root: &Path, id: &str, state: &str) {
    let terminal = matches!(state, "exited" | "killed");
    let status = json!({
        "state": state,
        "child_pid": null,
        "exit_code": if terminal { Some(0) } else { None },
        "last_change": chrono::Utc::now(),
    });
    let path = session_dir(root, id).join("status.json");
    fs::write(path.with_extension("tmp"), status.to_string()).unwrap();
    fs::rename(path.with_extension("tmp"), path).unwrap();
}

fn append_log(root: &Path, id: &str, bytes: &[u8]) {
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(session_dir(root, id).join("output.log"))
        .unwrap();
    file.write_all(bytes).unwrap();
}

/// The pid of a process that has already exited.
fn dead_pid() -> u32 {
    let mut child = Command::new("true").spawn().unwrap();
    child.wait().unwrap();
    child.id()
}

/// A live process to stand in for a running worker.
struct Owner(Child);

impl Owner {
    fn new() -> Self {
        Self(Command::new("sleep").arg("60").spawn().unwrap())
    }
    fn pid(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Wait for `child` to exit within `timeout`; kill it and fail otherwise.
fn finish(mut child: Child, timeout: Duration, what: &str) -> (i32, String) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            let mut stdout = String::new();
            child
                .stdout
                .take()
                .unwrap()
                .read_to_string(&mut stdout)
                .unwrap();
            return (status.code().unwrap_or(-1), stdout);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{what} did not return within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn spawn(root: &Path, args: &[&str]) -> Child {
    command(root, args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn readers_treat_a_dead_worker_as_finished() {
    let root = temp_root("dead");
    write_session(&root, "dead", dead_pid(), "running", b"hello\n");

    let (code, stdout) = finish(
        spawn(&root, &["log", "-s", "dead", "--follow"]),
        Duration::from_secs(10),
        "log --follow",
    );
    assert_eq!((code, stdout.as_str()), (0, "hello\n"));

    let (code, _) = finish(
        spawn(&root, &["expect", "-s", "dead", "--timeout", "0", "nope"]),
        Duration::from_secs(10),
        "expect --timeout 0",
    );
    assert_eq!(code, 1);

    let (code, _) = finish(
        spawn(
            &root,
            &["expect", "-s", "dead", "--screen", "--timeout", "0", "nope"],
        ),
        Duration::from_secs(10),
        "expect --screen --timeout 0",
    );
    assert_eq!(code, 1);

    let whole = json_of(&cli(&root, &["log", "-s", "dead", "--json"]));
    assert_eq!(whole["done"], true);
    let since = json_of(&cli(
        &root,
        &["log", "-s", "dead", "--since", "0", "--json"],
    ));
    assert_eq!(since["done"], true);

    // `status --json` says so too, in `list --json`'s terms.
    let status = json_of(&cli(&root, &["status", "-s", "dead", "--json"]));
    assert_eq!(status["status"]["state"], "running");
    assert_eq!(status["status"]["alive"], false);
    assert_eq!(status["status"]["status"], "dead");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn status_json_reports_a_live_owner() {
    let root = temp_root("live-status");
    let owner = Owner::new();
    write_session(&root, "live", owner.pid(), "running", b"");
    let status = json_of(&cli(&root, &["status", "-s", "live", "--json"]));
    assert_eq!(status["status"]["alive"], true);
    assert_eq!(status["status"]["status"], "running");
    set_state(&root, "live", "exited");
    let status = json_of(&cli(&root, &["status", "-s", "live", "--json"]));
    assert_eq!(status["status"]["alive"], false);
    assert_eq!(status["status"]["status"], "exited");
    drop(owner);
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn follow_grep_matches_lines_split_across_polls() {
    let root = temp_root("follow-grep");
    let owner = Owner::new();
    write_session(&root, "s", owner.pid(), "running", b"ok\nERROR: ");
    // A first run of a fresh binary can be slow to start (code signing
    // checks); warm it up so the follower reads the first half on its own.
    cli(&root, &["--version"]);
    let follow = spawn(&root, &["log", "-s", "s", "-f", "--grep", "ERROR: disk"]);
    std::thread::sleep(Duration::from_millis(1000));
    append_log(&root, "s", b"disk full\nfine\nERROR: disk again");
    std::thread::sleep(Duration::from_millis(500));
    set_state(&root, "s", "exited");
    let (code, stdout) = finish(follow, Duration::from_secs(10), "log -f --grep");
    assert_eq!(code, 0);
    // The unterminated last line is flushed once the session ended.
    assert_eq!(stdout, "ERROR: disk full\nERROR: disk again\n");
    drop(owner);
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn since_grep_only_consumes_complete_lines_while_running() {
    let root = temp_root("since-grep");
    let owner = Owner::new();
    write_session(&root, "s", owner.pid(), "running", b"ok\nERROR: ");
    let first = json_of(&cli(
        &root,
        &[
            "log", "-s", "s", "--since", "0", "--grep", "ERROR", "--json",
        ],
    ));
    assert_eq!(first["text"], "");
    assert_eq!(first["offset"], 3);
    assert_eq!(first["done"], false);

    append_log(&root, "s", b"disk full\nERROR: tail");
    let second = json_of(&cli(
        &root,
        &[
            "log", "-s", "s", "--since", "3", "--grep", "ERROR", "--json",
        ],
    ));
    assert_eq!(second["text"], "ERROR: disk full\n");
    assert_eq!(second["offset"], 20);

    // Once finished, the unterminated last line is part of the result.
    set_state(&root, "s", "exited");
    let last = json_of(&cli(
        &root,
        &[
            "log", "-s", "s", "--since", "20", "--grep", "ERROR", "--json",
        ],
    ));
    assert_eq!(last["text"], "ERROR: tail\n");
    assert_eq!(last["offset"], 31);
    assert_eq!(last["done"], true);
    drop(owner);
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn log_reads_the_file_directly_and_tails_from_the_end() {
    let root = temp_root("tail");
    let owner = Owner::new();
    let mut log = Vec::new();
    for i in 0..20_000 {
        log.extend_from_slice(format!("\x1b[32mline {i}\x1b[0m\n").as_bytes());
    }
    log.extend_from_slice(b"partial");
    write_session(&root, "s", owner.pid(), "running", &log);

    let tail = cli(&root, &["log", "-s", "s", "--tail", "3"]);
    assert_eq!(
        String::from_utf8_lossy(&tail.stdout),
        "line 19998\nline 19999\npartial"
    );
    let raw = cli(&root, &["log", "-s", "s", "--tail", "1", "--raw"]);
    assert_eq!(String::from_utf8_lossy(&raw.stdout), "partial");
    let grep = cli(
        &root,
        &["log", "-s", "s", "--tail", "2", "--grep", "line 1000[0-9]$"],
    );
    assert_eq!(
        String::from_utf8_lossy(&grep.stdout),
        "line 10008\nline 10009\n"
    );
    // The offset is the length that was read, so `--since offset` resumes
    // without a gap.
    let whole = json_of(&cli(&root, &["log", "-s", "s", "--json"]));
    assert_eq!(whole["offset"], log.len() as u64);
    assert!(
        whole["text"]
            .as_str()
            .unwrap()
            .ends_with("line 19999\npartial")
    );

    // `-f --tail N` starts at the last N lines, like `tail -f`.
    set_state(&root, "s", "exited");
    let (code, stdout) = finish(
        spawn(&root, &["log", "-s", "s", "-f", "--tail", "2"]),
        Duration::from_secs(10),
        "log -f --tail",
    );
    assert_eq!((code, stdout.as_str()), (0, "line 19999\npartial"));
    drop(owner);
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn list_keeps_the_start_time_of_a_session_without_status() {
    let root = temp_root("no-status");
    write_session(&root, "orphan", dead_pid(), "running", b"");
    fs::remove_file(session_dir(&root, "orphan").join("status.json")).unwrap();
    let meta_path = session_dir(&root, "orphan").join("meta.json");
    let mut started: Value = serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
    started["started_at"] = json!(chrono::Utc::now() - chrono::Duration::days(3));
    fs::write(&meta_path, started.to_string()).unwrap();
    let rows = json_of(&cli(&root, &["list", "--json"]));
    let row = &rows.as_array().unwrap()[0];
    assert_eq!(row["status"], "dead");
    let parse = |v: &Value| {
        v.as_str()
            .unwrap()
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap()
    };
    assert_eq!(parse(&row["last_change"]), parse(&started["started_at"]));
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn screenshot_after_exit_uses_the_last_terminal_size() {
    let root = temp_root("size");
    let run = json_of(&cli(
        &root,
        &[
            "run",
            "-d",
            "--json",
            "--size",
            "100x10",
            "--",
            "sh",
            "-c",
            "sleep 1; printf '\\033[2;120HX'",
        ],
    ));
    let id = run["id"].as_str().unwrap().to_string();
    let resized = cli(&root, &["resize", "-s", &id, "130x20"]);
    assert!(resized.status.success(), "{resized:?}");
    let wait = cli(&root, &["wait", "-s", &id, "--timeout", "20s"]);
    assert_eq!(wait.status.code(), Some(0), "{wait:?}");
    // Wait for the worker itself to be gone so the disk fallback renders.
    let meta: Value =
        serde_json::from_slice(&fs::read(session_dir(&root, &id).join("meta.json")).unwrap())
            .unwrap();
    let pid = meta["babysit_pid"].as_u64().unwrap() as i32;
    let deadline = Instant::now() + Duration::from_secs(10);
    while unsafe { libc_kill(pid, 0) } == 0 {
        assert!(Instant::now() < deadline, "worker did not exit");
        std::thread::sleep(Duration::from_millis(20));
    }
    let shot = json_of(&cli(&root, &["screenshot", "-s", &id, "--format", "json"]));
    assert_eq!(
        (shot["cols"].as_u64(), shot["rows"].as_u64()),
        (Some(130), Some(20)),
        "{shot}"
    );
    let plain = cli(&root, &["screenshot", "-s", &id]);
    let text = String::from_utf8_lossy(&plain.stdout);
    let line = text.lines().nth(1).unwrap();
    assert_eq!(line.chars().position(|c| c == 'X'), Some(119), "{text}");
    fs::remove_dir_all(&root).unwrap();
}

unsafe extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}
