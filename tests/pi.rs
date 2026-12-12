#![cfg(unix)]

//! `babysit pi install/uninstall/path` against a fake `pi` that records its
//! argv. The real `pi` (and ~/.pi) is never touched: every command runs with a
//! temporary HOME and either `BABYSIT_PI` pointing at the fake or an empty
//! PATH.

use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn temp_root(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "babysit-pi-{label}-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
    ));
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// A fake `pi`: appends its argv to `<root>/pi-calls` and prints
/// `<root>/pi-list` for `pi list`.
fn fake_pi(root: &Path, list: &str) -> PathBuf {
    let pi = root.join("fake-pi");
    std::fs::write(root.join("pi-list"), list).unwrap();
    std::fs::write(
        &pi,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{calls}'\nif [ \"$1\" = list ]; then cat '{list}'; fi\n",
            calls = root.join("pi-calls").display(),
            list = root.join("pi-list").display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&pi, std::fs::Permissions::from_mode(0o755)).unwrap();
    pi
}

fn babysit(root: &Path, pi: Option<&Path>, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_babysit"));
    command
        .env("HOME", root)
        .env_remove("PI_CODING_AGENT_DIR")
        .args(args);
    match pi {
        Some(pi) => command.env("BABYSIT_PI", pi),
        None => command
            .env_remove("BABYSIT_PI")
            .env("PATH", root.join("empty")),
    };
    command.output().unwrap()
}

fn json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn calls(root: &Path) -> Vec<String> {
    std::fs::read_to_string(root.join("pi-calls"))
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

#[test]
fn install_writes_files_replaces_npm_entry_and_registers_dir() {
    let root = temp_root("install");
    let dir = root.join(".babysit/pi");
    let pi = fake_pi(
        &root,
        "User packages:\n  npm:@yusukeshib/pi-babysit@0.x\n    /x/node_modules/@yusukeshib/pi-babysit\n",
    );
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("stale.ts"), "old").unwrap();

    let result = json(&babysit(&root, Some(&pi), &["pi", "install", "--json"]));
    assert_eq!(result["dir"], dir.to_string_lossy().as_ref());
    assert_eq!(result["removed"], serde_json::json!(["stale.ts"]));
    assert_eq!(result["pi"]["removed_npm"], true);
    assert_eq!(result["pi"]["installed"], true);
    let package: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("package.json")).unwrap()).unwrap();
    assert_eq!(package["version"], env!("CARGO_PKG_VERSION"));
    assert!(dir.join("index.ts").is_file() && !dir.join("stale.ts").exists());
    assert_eq!(
        calls(&root),
        vec![
            "list".to_string(),
            "remove npm:@yusukeshib/pi-babysit".to_string(),
            format!("install {}", dir.display()),
        ]
    );

    // Already registered and no npm entry: only `pi list` runs.
    std::fs::write(
        root.join("pi-list"),
        format!(
            "User packages:\n  ../../.babysit/pi\n    {}\n",
            dir.display()
        ),
    )
    .unwrap();
    std::fs::remove_file(root.join("pi-calls")).unwrap();
    let result = json(&babysit(&root, Some(&pi), &["pi", "install", "--json"]));
    assert_eq!(result["pi"]["already_installed"], true);
    assert_eq!(calls(&root), vec!["list".to_string()]);

    // --files-only never runs pi.
    std::fs::remove_file(root.join("pi-calls")).unwrap();
    json(&babysit(
        &root,
        Some(&pi),
        &["pi", "install", "--files-only", "--json"],
    ));
    assert!(calls(&root).is_empty());

    // uninstall unregisters and deletes the dir.
    let result = json(&babysit(&root, Some(&pi), &["pi", "uninstall", "--json"]));
    assert_eq!(result["unregistered"], true);
    assert!(!dir.exists());
    assert_eq!(
        calls(&root),
        vec!["list".to_string(), format!("remove {}", dir.display())]
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn install_without_pi_writes_files_and_prints_the_command() {
    let root = temp_root("nopi");
    let dir = root.join(".babysit/pi");
    let output = babysit(&root, None, &["pi", "install"]);
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&format!("pi install {}", dir.display())),
        "{stdout}"
    );
    assert!(dir.join("index.ts").is_file());

    let path = babysit(&root, None, &["pi", "path"]);
    assert_eq!(
        String::from_utf8_lossy(&path.stdout).trim(),
        dir.to_string_lossy()
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn uninstall_unregisters_a_dir_that_no_longer_exists() {
    let root = temp_root("gone");
    let dir = root.join(".babysit/pi");
    // Deleted by hand, but pi still lists it: as its source only, relative
    // to pi's agent dir, without the resolved path of an existing dir.
    let pi = fake_pi(&root, "User packages:\n  ../../.babysit/pi\n");
    let result = json(&babysit(&root, Some(&pi), &["pi", "uninstall", "--json"]));
    assert_eq!(result["unregistered"], true);
    assert_eq!(
        calls(&root),
        vec!["list".to_string(), format!("remove {}", dir.display())]
    );
    assert!(!dir.exists());
    std::fs::remove_dir_all(&root).unwrap();
}
