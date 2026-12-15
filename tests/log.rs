#![cfg(unix)]

//! `log --raw --since/--until/--skip-json/--skip-partial/--last-kept` against
//! a finished session's log.

use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn temp_home(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "babysit-log-{label}-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
    ));
    fs::create_dir_all(&root).unwrap();
    root
}

#[derive(Clone, Copy)]
enum Worker {
    /// The session exited.
    Finished,
    /// The session runs; this test process stands in for its worker.
    Running,
    /// The session is `running`, but its worker is gone.
    Dead,
}

/// A finished session whose output log holds `log`.
fn write_session(home: &Path, id: &str, log: &[u8]) {
    write_session_as(home, id, log, Worker::Finished);
}

fn write_session_as(home: &Path, id: &str, log: &[u8], worker: Worker) {
    let dir = home.join(".babysit/sessions").join(id);
    fs::create_dir_all(&dir).unwrap();
    let now = chrono::Utc::now();
    let owner = match worker {
        Worker::Finished | Worker::Running => std::process::id(),
        Worker::Dead => {
            let mut child = Command::new("true").spawn().unwrap();
            child.wait().unwrap();
            child.id()
        }
    };
    let meta = json!({
        "id": id,
        "cmd": ["pi", "--mode", "rpc"],
        "babysit_pid": owner,
        "started_at": now,
        "tty": false,
    });
    fs::write(dir.join("meta.json"), meta.to_string()).unwrap();
    let finished = matches!(worker, Worker::Finished);
    let status = json!({
        "state": if finished { "exited" } else { "running" },
        "child_pid": null,
        "exit_code": if finished { Some(0) } else { None },
        "last_change": now,
    });
    fs::write(dir.join("status.json"), status.to_string()).unwrap();
    fs::write(dir.join("output.log"), log).unwrap();
}

fn log(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_babysit"))
        .env("HOME", home)
        .args(["log", "-s", "rpc"])
        .args(args)
        .output()
        .unwrap()
}

fn marker(n: usize) -> Vec<u8> {
    format!("\x1b_babysit-skip:{n}\x1b\\\n").into_bytes()
}

const START: &str = "{\"type\":\"agent_start\"}\n";
const UPDATE: &str = "{\"type\":\"message_update\",\"delta\":\"h\u{e9}\"}\n";
const TAIL: &str = "{\"type\":\"agent_end\",\"messages\":[";

fn agent_end() -> String {
    format!(
        "{{\"type\":\"agent_end\",\"messages\":[\"{}\"]}}\n",
        "x".repeat(600_000)
    )
}

fn response() -> String {
    format!(
        "{{\"id\":\"1\",\"type\":\"response\",\"command\":\"get_messages\",\"success\":true,\"data\":{{\"m\":\"{}\"}}}}\r\n",
        "y".repeat(300_000)
    )
}

fn sample() -> Vec<u8> {
    format!("{START}{}{UPDATE}{}{START}{TAIL}", agent_end(), response()).into_bytes()
}

const SKIP: [&str; 4] = [
    "--skip-json",
    "type=agent_end",
    "--skip-json",
    "type=response,command=get_messages",
];

#[test]
fn skip_json_replaces_lines_and_keeps_offsets() {
    let home = temp_home("skip");
    let bytes = sample();
    write_session_as(&home, "rpc", &bytes, Worker::Running);
    let (end, resp) = (agent_end(), response());

    let mut expected = START.as_bytes().to_vec();
    expected.extend(marker(end.len()));
    expected.extend(UPDATE.as_bytes());
    expected.extend(marker(resp.len()));
    expected.extend(START.as_bytes());

    // Whole log of a running session: the unfinished matching last line is
    // held back.
    let out = log(&home, &[&["--raw"][..], &SKIP].concat());
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, expected);

    // --json offset stops before the held-back line.
    let out = log(
        &home,
        &[&["--raw", "--since", "0", "--json"][..], &SKIP].concat(),
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["offset"], (bytes.len() - TAIL.len()) as u64);
    assert_eq!(v["text"].as_str().unwrap().as_bytes(), expected);
    assert_eq!(v["done"], false);

    // Once the session has finished (here: its worker died), the line will
    // never be complete: it is output unchanged and `offset` reaches the end.
    write_session_as(&home, "rpc", &bytes, Worker::Dead);
    let out = log(
        &home,
        &[&["--raw", "--since", "0", "--json"][..], &SKIP].concat(),
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let mut all = expected.clone();
    all.extend(TAIL.as_bytes());
    assert_eq!(v["offset"], bytes.len() as u64);
    assert_eq!(v["text"].as_str().unwrap().as_bytes(), all);
    assert_eq!(v["done"], true);
    write_session(&home, "rpc", &bytes);

    // --until inside the agent_end line completes it as a marker.
    let until = (START.len() + 10).to_string();
    let out = log(
        &home,
        &[
            &["--raw", "--since", "0", "--until", &until, "--json"][..],
            &SKIP,
        ]
        .concat(),
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let mut want = START.as_bytes().to_vec();
    want.extend(marker(end.len()));
    assert_eq!(v["text"].as_str().unwrap().as_bytes(), want);
    assert_eq!(v["offset"], (START.len() + end.len()) as u64);

    // --since inside a skippable line passes its rest unchanged.
    let since = (START.len() + end.len() + UPDATE.len() + 5).to_string();
    let until = (START.len() + end.len() + UPDATE.len() + 6).to_string();
    let out = log(
        &home,
        &[&["--raw", "--since", &since, "--until", &until][..], &SKIP].concat(),
    );
    assert_eq!(out.stdout, resp.as_bytes()[5..]);

    fs::remove_dir_all(&home).ok();
}

#[test]
fn raw_since_until_is_byte_exact() {
    let home = temp_home("exact");
    let bytes = b"a\xff\xfe\n\x1b[31mred\x1b[0m\nthird\nfour".to_vec();
    write_session(&home, "rpc", &bytes);

    let out = log(&home, &["--raw", "--since", "0"]);
    assert_eq!(out.stdout, bytes);
    let out = log(&home, &["--raw", "--since", "1", "--until", "4"]);
    assert_eq!(out.stdout, &bytes[1..4]);
    let out = log(&home, &["--raw", "--since", "0", "--until", "0", "--json"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["text"], "");
    assert_eq!(v["offset"], 0);
    let out = log(&home, &["--raw", "--since", "4", "--until", "6", "--json"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["text"], "\x1b[31mred\x1b[0m\n");
    assert_eq!(v["offset"], 17);
    // Without --raw the range is ANSI-stripped.
    let out = log(&home, &["--since", "4", "--until", "6"]);
    assert_eq!(out.stdout, b"red\n");

    fs::remove_dir_all(&home).ok();
}

fn json_log(home: &Path, args: &[&str]) -> Value {
    let out = log(home, args);
    assert!(out.status.success(), "{args:?}: {out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn skip_partial_replaces_the_line_since_starts_in() {
    let home = temp_home("partial");
    let bytes = sample();
    write_session(&home, "rpc", &bytes);
    let (end, resp) = (agent_end(), response());
    let since = START.len() + 5;
    let s = since.to_string();

    // The rest of the agent_end line becomes one marker; the rest of the log
    // follows unchanged (the finished session's unfinished line included).
    let v = json_log(&home, &["--raw", "--since", &s, "--skip-partial", "--json"]);
    let mut want = marker(end.len() - 5);
    want.extend(UPDATE.as_bytes());
    want.extend(resp.as_bytes());
    want.extend(START.as_bytes());
    want.extend(TAIL.as_bytes());
    assert_eq!(v["text"].as_str().unwrap().as_bytes(), want);
    assert_eq!(v["offset"], bytes.len() as u64);

    // With --skip-json, the following lines are judged as usual.
    let out = log(
        &home,
        &[&["--raw", "--since", &s, "--skip-partial"][..], &SKIP].concat(),
    );
    let mut want = marker(end.len() - 5);
    want.extend(UPDATE.as_bytes());
    want.extend(marker(resp.len()));
    want.extend(START.as_bytes());
    want.extend(TAIL.as_bytes());
    assert_eq!(out.stdout, want);

    // --until inside the line: output ends after its marker.
    let until = (START.len() + 10).to_string();
    let v = json_log(
        &home,
        &[
            "--raw",
            "--since",
            &s,
            "--until",
            &until,
            "--skip-partial",
            "--json",
        ],
    );
    assert_eq!(
        v["text"].as_str().unwrap().as_bytes(),
        marker(end.len() - 5)
    );
    assert_eq!(v["offset"], (START.len() + end.len()) as u64);

    // At a line start (and at 0) the flag does nothing.
    let at = START.len().to_string();
    let out = log(
        &home,
        &["--raw", "--since", &at, "--until", &until, "--skip-partial"],
    );
    assert_eq!(out.stdout, end.as_bytes());
    let out = log(&home, &["--raw", "--since", "0", "--skip-partial"]);
    assert_eq!(out.stdout, bytes);

    // Inside the unfinished last line of a running session: held back, the
    // offset stays at --since. Once finished, its rest is output unchanged.
    let in_tail = bytes.len() - 3;
    let t = in_tail.to_string();
    write_session_as(&home, "rpc", &bytes, Worker::Running);
    let v = json_log(&home, &["--raw", "--since", &t, "--skip-partial", "--json"]);
    assert_eq!(v["text"], "");
    assert_eq!(v["offset"], in_tail as u64);
    write_session_as(&home, "rpc", &bytes, Worker::Dead);
    let v = json_log(&home, &["--raw", "--since", &t, "--skip-partial", "--json"]);
    assert_eq!(v["text"].as_str().unwrap().as_bytes(), &bytes[in_tail..]);
    assert_eq!(v["offset"], bytes.len() as u64);

    // --follow: the same output as a single read of the finished log.
    let out = follow_until_exit(&home, &["--raw", "--since", &s, "--skip-partial"]);
    let mut want = marker(end.len() - 5);
    want.extend(UPDATE.as_bytes());
    want.extend(resp.as_bytes());
    want.extend(START.as_bytes());
    want.extend(TAIL.as_bytes());
    assert_eq!(out.stdout, want);

    fs::remove_dir_all(&home).ok();
}

fn kept_line(i: usize) -> String {
    format!(
        "{{\"type\":\"message_update\",\"i\":{i},\"d\":\"{}\"}}\n",
        "k".repeat(1000)
    )
}

fn tool_result() -> String {
    format!(
        "{{\"type\":\"message_start\",\"message\":{{\"role\":\"toolResult\",\"toolCallId\":\"x\",\"content\":[\"{}\"]}}}}\n",
        "t".repeat(400_000)
    )
}

const TOOL: [&str; 2] = ["--skip-json", "type=message_start,message.role=toolResult"];

/// Expand the markers of `out`, read from `since`: every other byte must be
/// the original one at its offset, and the output must end at `offset`.
/// Returns the number of bytes that are not markers.
fn assert_exact(orig: &[u8], since: usize, out: &[u8], offset: usize) -> usize {
    let mut pos = since;
    let mut kept = 0;
    for l in out.split_inclusive(|&b| b == b'\n') {
        if let Some(n) = l
            .strip_prefix(b"\x1b_babysit-skip:")
            .and_then(|r| r.strip_suffix(b"\x1b\\\n"))
        {
            pos += std::str::from_utf8(n).unwrap().parse::<usize>().unwrap();
        } else {
            assert_eq!(l, &orig[pos..pos + l.len()], "bytes at {pos}");
            pos += l.len();
            kept += l.len();
        }
    }
    assert_eq!(pos, offset);
    kept
}

#[test]
fn skip_json_dotted_keys_match_nested_members() {
    let home = temp_home("nested");
    let tool = tool_result();
    let user = "{\"type\":\"message_start\",\"message\":{\"role\":\"user\"}}\n";
    let bytes = format!("{START}{tool}{user}").into_bytes();
    write_session(&home, "rpc", &bytes);
    let out = log(&home, &[&["--raw", "--since", "0"][..], &TOOL].concat());
    let mut want = START.as_bytes().to_vec();
    want.extend(marker(tool.len()));
    want.extend(user.as_bytes());
    assert_eq!(out.stdout, want);
    fs::remove_dir_all(&home).ok();
}

#[test]
fn last_kept_outputs_the_end_of_the_kept_lines() {
    let home = temp_home("last-kept");
    // Kept lines, then an end dominated by huge skipped lines.
    let mut lines = vec![(START.to_string(), false)];
    lines.extend((0..40).map(|i| (kept_line(i), false)));
    lines.push((agent_end(), true));
    lines.push((tool_result(), true));
    lines.push((agent_end(), true));
    lines.extend((40..43).map(|i| (kept_line(i), false)));
    lines.push((agent_end(), true));
    let bytes: Vec<u8> = lines.iter().flat_map(|(l, _)| l.bytes()).collect();
    let mut starts = Vec::new();
    let mut at = 0;
    for (l, _) in &lines {
        starts.push(at);
        at += l.len();
    }
    write_session(&home, "rpc", &bytes);
    let skip = [&SKIP[..], &TOOL].concat();
    let len = bytes.len();
    let since = 7; // inside the first line
    let run = |until: usize, target: usize| {
        let (s, u, t) = (since.to_string(), until.to_string(), target.to_string());
        let args = [
            &["--raw", "--since", &s, "--until", &u, "--last-kept", &t][..],
            &skip,
        ]
        .concat();
        let v = json_log(&home, &[&args[..], &["--json"]].concat());
        let text = v["text"].as_str().unwrap().as_bytes().to_vec();
        let offset = v["offset"].as_u64().unwrap() as usize;
        // Without --json the same bytes.
        assert_eq!(log(&home, &args).stdout, text);
        (text, offset)
    };
    let kept_sum = |r: std::ops::Range<usize>| -> usize {
        lines[r].iter().filter(|l| !l.1).map(|l| l.0.len()).sum()
    };

    // The 3 kept lines after the skipped ones hold ~3 KiB; 5000 bytes need
    // two more before them.
    let (text, offset) = run(len, 5000);
    let s = starts[39];
    let mut want = marker(s - since);
    want.extend(lines[39].0.bytes());
    want.extend(lines[40].0.bytes());
    want.extend(marker(lines[41].0.len()));
    want.extend(marker(lines[42].0.len()));
    want.extend(marker(lines[43].0.len()));
    for l in &lines[44..47] {
        want.extend(l.0.bytes());
    }
    want.extend(marker(lines[47].0.len()));
    assert_eq!(text, want);
    assert_eq!(offset, len);
    assert_eq!(
        assert_exact(&bytes, since, &text, offset),
        kept_sum(39..lines.len())
    );
    assert!(text.len() < 10_000);

    // --until inside the second agent_end: it is the last line.
    let until = starts[43] + 100;
    let (text, offset) = run(until, 2500);
    assert_eq!(offset, starts[44]);
    let mut want = marker(starts[38] - since);
    want.extend(lines[38].0.bytes());
    want.extend(lines[39].0.bytes());
    want.extend(lines[40].0.bytes());
    for l in &lines[41..44] {
        want.extend(marker(l.0.len()));
    }
    assert_eq!(text, want);

    // Never reached: from the first line start after --since, the partial
    // first line being the first marker.
    let (text, offset) = run(len, 1 << 30);
    assert!(text.starts_with(&marker(START.len() - since)));
    assert_eq!(
        assert_exact(&bytes, since, &text, offset),
        kept_sum(1..lines.len())
    );

    // S == --since at a line start: nothing extra.
    let (s, u) = (starts[46].to_string(), len.to_string());
    let args = [
        &[
            "--raw",
            "--since",
            &s,
            "--until",
            &u,
            "--last-kept",
            "100000",
        ][..],
        &skip,
    ]
    .concat();
    let out = log(&home, &args);
    let mut want = lines[46].0.as_bytes().to_vec();
    want.extend(marker(lines[47].0.len()));
    assert_eq!(out.stdout, want);

    fs::remove_dir_all(&home).ok();
}

/// `log -f` with `args` on a session whose worker is gone: it must stop on
/// its own.
fn follow_until_exit(home: &Path, args: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_babysit"))
        .env("HOME", home)
        .args(["log", "-s", "rpc", "-f"])
        .args(args)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Drained while waiting, so a large output cannot block the child.
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut stdout, &mut buf).unwrap();
        buf
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            panic!("log -f did not stop after the worker died");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let out = Output {
        status,
        stdout: reader.join().unwrap(),
        stderr: Vec::new(),
    };
    assert!(out.status.success(), "{out:?}");
    out
}

#[test]
fn follow_with_skip_json_stops_when_the_worker_dies() {
    let home = temp_home("follow");
    let bytes = sample();
    // A running session whose worker is gone: `log -f` must not wait
    // forever, and outputs everything, the unfinished last line unchanged.
    write_session_as(&home, "rpc", &bytes, Worker::Dead);
    let out = follow_until_exit(&home, &[&["--raw"][..], &SKIP].concat());
    let mut expected = START.as_bytes().to_vec();
    expected.extend(marker(agent_end().len()));
    expected.extend(UPDATE.as_bytes());
    expected.extend(marker(response().len()));
    expected.extend(START.as_bytes());
    expected.extend(TAIL.as_bytes());
    assert_eq!(out.stdout, expected);
    fs::remove_dir_all(&home).ok();
}

#[test]
fn new_flags_reject_bad_combinations() {
    let home = temp_home("usage");
    write_session(&home, "rpc", b"x\n");
    for args in [
        &["--until", "5"][..],
        &["--since", "0", "--until", "5", "--follow"],
        &["--since", "0", "--until", "5", "--grep", "x"],
        &["--skip-json", "type=x"],
        &["--raw", "--skip-json", "type"],
        &["--raw", "--skip-json", "type=x", "--tail", "3"],
        &["--since", "1", "--skip-partial"],
        &["--raw", "--skip-partial"],
        &["--raw", "--follow", "--skip-partial"],
        &["--raw", "--since", "1", "--skip-partial", "--grep", "x"],
        &["--raw", "--since", "1", "--skip-partial", "--tail", "3"],
        &["--raw", "--since", "1", "--skip-partial", "--timestamps"],
        &["--since", "0", "--until", "5", "--last-kept", "9"],
        &["--raw", "--until", "5", "--last-kept", "9"],
        &["--raw", "--since", "0", "--last-kept", "9"],
        &["--raw", "--since", "0", "--until", "5", "--last-kept", "x"],
        &[
            "--raw",
            "--since",
            "0",
            "--until",
            "5",
            "--last-kept",
            "9",
            "--follow",
        ],
        &[
            "--raw",
            "--since",
            "0",
            "--until",
            "5",
            "--last-kept",
            "9",
            "--grep",
            "x",
        ],
        &[
            "--raw",
            "--since",
            "0",
            "--until",
            "5",
            "--last-kept",
            "9",
            "--json",
            "--timestamps",
        ],
    ] {
        let out = log(&home, args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
    }
    fs::remove_dir_all(&home).ok();
}

#[test]
fn timestamps_with_until_return_only_the_rows_of_the_range() {
    let home = temp_home("timestamps");
    // Lines [0,4), [4,10), [10,16), [16,18).
    write_session(&home, "rpc", b"one\ntwo 2\nthree\nfo");
    let sidecar = b"[0,6,100]\n[6,3,200]\n\xffjunk\n[9,4,300]\n[13,5,400]\n";
    fs::write(
        home.join(".babysit/sessions/rpc/output.timestamps.jsonl"),
        sidecar,
    )
    .unwrap();
    let read = |since: &str, until: Option<&str>| {
        let mut args = vec!["--raw", "--json", "--timestamps", "--since", since];
        if let Some(until) = until {
            args.extend(["--until", until]);
        }
        let out = log(&home, &args);
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    assert_eq!(
        read("4", Some("10")),
        json!({
            "text": "two 2\n",
            "offset": 10,
            "done": true,
            "timestamps": [[4, 2, 100], [6, 3, 200], [9, 1, 300]],
        })
    );
    // --until inside a line completes it; the rows follow the returned range.
    assert_eq!(
        read("10", Some("12"))["timestamps"],
        json!([[10, 3, 300], [13, 3, 400]])
    );
    // Without --until: to the end of the log.
    assert_eq!(
        read("10", None)["timestamps"],
        json!([[10, 3, 300], [13, 5, 400]])
    );
    fs::remove_dir_all(&home).ok();
}
