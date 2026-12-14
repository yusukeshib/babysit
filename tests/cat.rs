#![cfg(unix)]

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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
    // A canonical path: the worker reports its directory resolved (macOS
    // temp dirs are behind a /var -> /private/var link).
    root.canonicalize().unwrap()
}

fn command(root: &Path) -> Command {
    let mut command = Command::new(bin());
    command
        .env("HOME", root)
        .env_remove("BABYSIT_NAMESPACE")
        .env_remove("BABYSIT_SESSION_ID");
    command
}

fn cli_in(root: &Path, cwd: &Path, args: &[&str]) -> Output {
    command(root).current_dir(cwd).args(args).output().unwrap()
}

fn ok(output: &Output) -> &[u8] {
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    &output.stdout
}

#[test]
fn cat_prints_files_by_absolute_home_and_session_relative_paths() {
    let root = temp_root("cat");
    let work = root.join("work");
    std::fs::create_dir_all(work.join("sub")).unwrap();
    // Not UTF-8, with a NUL: the bytes come through unchanged.
    let bytes: Vec<u8> = (0..=255u8).chain([0, 0xff, b'\n']).collect();
    std::fs::write(work.join("sub/data.bin"), &bytes).unwrap();

    let started: Value = serde_json::from_slice(ok(&cli_in(
        &root,
        &work,
        &[
            "run", "-d", "--json", "--no-tty", "--id", "catter", "--", "sleep", "30",
        ],
    )))
    .unwrap();
    assert_eq!(started["id"], "catter");

    // The session's working directory is recorded and listed.
    let list: Value =
        serde_json::from_slice(ok(&cli_in(&root, &root, &["list", "--json"]))).unwrap();
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "catter")
        .unwrap();
    assert_eq!(row["cwd"], work.to_str().unwrap());

    let abs = work.join("sub/data.bin");
    assert_eq!(
        ok(&cli_in(&root, &root, &["cat", abs.to_str().unwrap()])),
        bytes
    );
    assert_eq!(
        ok(&cli_in(&root, &root, &["cat", "~/work/sub/data.bin"])),
        bytes
    );
    // Relative: against the session's directory with -s, else the current one.
    assert_eq!(
        ok(&cli_in(
            &root,
            &root,
            &["cat", "-s", "catter", "sub/data.bin"]
        )),
        bytes
    );
    assert_eq!(ok(&cli_in(&root, &work, &["cat", "sub/data.bin"])), bytes);

    // A directory and a missing file are errors.
    let dir = cli_in(&root, &root, &["cat", "-s", "catter", "sub"]);
    assert!(!dir.status.success());
    assert!(String::from_utf8_lossy(&dir.stderr).contains("is a directory"));
    let missing = cli_in(&root, &root, &["cat", "-s", "catter", "nope"]);
    assert!(!missing.status.success());
    assert!(missing.stdout.is_empty());

    // A path as a model types a macOS screenshot's name (a plain space
    // before PM, a narrow no-break space on disk) finds the file, as pi's
    // `read` does; the error for a missing one names the path given.
    std::fs::write(work.join("Shot at 7.36.35\u{202F}PM.png"), b"png").unwrap();
    assert_eq!(
        ok(&cli_in(&root, &work, &["cat", "Shot at 7.36.35 PM.png"])),
        b"png"
    );
    let missing = cli_in(&root, &work, &["cat", "Shot at 7.36.36 PM.png"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("Shot at 7.36.36 PM.png"));

    // An unknown session is an error for absolute paths too, as for relative
    // ones.
    for path in [abs.to_str().unwrap(), "sub/data.bin"] {
        let typo = cli_in(&root, &root, &["cat", "-s", "nosuch", path]);
        assert!(!typo.status.success(), "cat -s nosuch {path} succeeded");
        assert!(typo.stdout.is_empty());
    }

    let _ = cli_in(&root, &root, &["kill", "-s", "catter"]);
}
