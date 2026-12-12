#![cfg(unix)]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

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
    root.canonicalize().unwrap()
}

fn command(root: &Path) -> Command {
    let mut command = Command::new(bin());
    command
        .env("HOME", root)
        .env_remove("BABYSIT_NAMESPACE")
        .env_remove("BABYSIT_SESSION_ID")
        .current_dir(root);
    command
}

fn cli(root: &Path, args: &[&str]) -> Output {
    command(root).args(args).output().unwrap()
}

/// Runs `babysit put -s <session> -- <name>` with `input` on stdin.
fn put(root: &Path, session: &str, name: &str, input: &[u8]) -> Output {
    let mut child = command(root)
        .args(["put", "-s", session, "--", name])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A rejected put may exit before reading: ignore the broken pipe.
    let _ = child.stdin.take().unwrap().write_all(input);
    child.wait_with_output().unwrap()
}

/// The path `put` printed, checked to be one line.
fn written(output: &Output) -> PathBuf {
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    let line = stdout.strip_suffix('\n').expect("one line");
    assert!(!line.contains('\n'), "{stdout:?}");
    PathBuf::from(line)
}

#[test]
fn put_writes_stdin_to_numbered_files_in_the_session_uploads() {
    let root = temp_root("put");
    let started = cli(
        &root,
        &[
            "run", "-d", "--json", "--no-tty", "--id", "putter", "--", "sleep", "30",
        ],
    );
    assert!(started.status.success());

    let uploads = root.join(".babysit/uploads/putter");
    // Not UTF-8, with a NUL: the bytes arrive unchanged.
    let bytes: Vec<u8> = (0..=255u8).chain([0, 0xff, b'\n']).collect();
    let first = written(&put(&root, "putter", "data.bin", &bytes));
    assert_eq!(first, uploads.join("data.bin"));
    assert!(first.is_absolute());
    assert_eq!(std::fs::read(&first).unwrap(), bytes);

    // An existing name is kept; the new file gets the next free number.
    let second = written(&put(&root, "putter", "data.bin", b"two"));
    assert_eq!(second, uploads.join("data 2.bin"));
    let third = written(&put(&root, "putter", "data.bin", b"three"));
    assert_eq!(third, uploads.join("data 3.bin"));
    assert_eq!(std::fs::read(&first).unwrap(), bytes);
    assert_eq!(std::fs::read(&second).unwrap(), b"two");
    assert_eq!(std::fs::read(&third).unwrap(), b"three");
    let noext = written(&put(&root, "putter", "Makefile", b""));
    assert_eq!(noext, uploads.join("Makefile"));
    assert_eq!(std::fs::read(&noext).unwrap(), b"");
    assert_eq!(
        written(&put(&root, "putter", "Makefile", b"x")),
        uploads.join("Makefile 2")
    );

    // No temp file is left behind.
    let mut names: Vec<String> = std::fs::read_dir(&uploads)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "Makefile",
            "Makefile 2",
            "data 2.bin",
            "data 3.bin",
            "data.bin"
        ]
    );

    let _ = cli(&root, &["kill", "-s", "putter"]);
}

#[test]
fn put_rejects_bad_names_and_unknown_sessions() {
    let root = temp_root("put-bad");
    let started = cli(
        &root,
        &[
            "run", "-d", "--json", "--no-tty", "--id", "putbad", "--", "sleep", "30",
        ],
    );
    assert!(started.status.success());

    for name in ["", ".", "..", "a/b", "../escape", "/etc/x"] {
        let output = put(&root, "putbad", name, b"x");
        assert!(!output.status.success(), "{name:?} was accepted");
        assert!(output.stdout.is_empty(), "{name:?}");
    }
    let unknown = put(&root, "nope", "a.txt", b"x");
    assert!(!unknown.status.success());
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("no session matching"));
    // Without `-s` or $BABYSIT_SESSION_ID there is no session.
    let missing = command(&root)
        .args(["put", "a.txt"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("no session selected"));

    // Nothing was written anywhere.
    assert!(!root.join(".babysit/uploads").exists());
    assert!(!root.join("escape").exists());
    assert!(!root.join(".babysit/uploads/putbad/a").exists());

    // Inside a session, $BABYSIT_SESSION_ID selects it, as for every other
    // session command.
    let nested = command(&root)
        .env("BABYSIT_SESSION_ID", "putbad")
        .args(["put", "a.txt"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(written(&nested), root.join(".babysit/uploads/putbad/a.txt"));

    let _ = cli(&root, &["kill", "-s", "putbad"]);
}
