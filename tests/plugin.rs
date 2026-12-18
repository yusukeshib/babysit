#![cfg(unix)]

//! `babysit plugin install/uninstall/path/list` against fake `pi` and
//! `claude` executables that record their argv. The real agents (and ~/.pi,
//! ~/.claude) are never touched: every command runs with a temporary HOME.

use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn temp_root(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "babysit-plugin-{label}-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
    ));
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// A fake `claude`: appends its argv to `<root>/claude-calls`; prints
/// `<root>/markets.json` for `plugin marketplace list` and
/// `<root>/plugins.json` for `plugin list`.
fn fake_claude(root: &Path, markets: &str, plugins: &str) -> PathBuf {
    let claude = root.join("fake-claude");
    std::fs::write(root.join("markets.json"), markets).unwrap();
    std::fs::write(root.join("plugins.json"), plugins).unwrap();
    std::fs::write(
        &claude,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{calls}'\ncase \"$*\" in\n  'plugin marketplace list --json') cat '{root}/markets.json';;\n  'plugin list --json') cat '{root}/plugins.json';;\nesac\n",
            calls = root.join("claude-calls").display(),
            root = root.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    claude
}

fn babysit(root: &Path, claude: Option<&Path>, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_babysit"));
    command.env("HOME", root).args(args);
    match claude {
        Some(claude) => command.env("BABYSIT_CLAUDE", claude),
        None => command
            .env_remove("BABYSIT_CLAUDE")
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
    std::fs::read_to_string(root.join("claude-calls"))
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

#[test]
fn claude_install_writes_the_plugin_and_registers_a_marketplace() {
    let root = temp_root("claude-install");
    let claude = fake_claude(&root, "[]", "[]");
    let out = json(&babysit(
        &root,
        Some(&claude),
        &["plugin", "install", "claude", "--json"],
    ));
    let dir = root.join(".babysit/claude");
    assert_eq!(out["dir"], dir.to_string_lossy().as_ref());
    assert_eq!(out["claude"]["marketplace"], "added");
    assert_eq!(out["claude"]["plugin"], "installed");
    assert!(dir.join(".claude-plugin/plugin.json").is_file());
    assert!(dir.join(".mcp.json").is_file());
    assert!(dir.join("hooks/hooks.json").is_file());
    // No code is shipped: the MCP server and hooks are `babysit claude ...`.
    assert!(!dir.join("dist").exists() && !dir.join("package.json").exists());
    assert_eq!(
        calls(&root),
        vec![
            "plugin marketplace list --json".to_string(),
            format!("plugin marketplace add {} --scope user", dir.display()),
            "plugin list --json".into(),
            "plugin install babysit@babysit --scope user".into(),
        ]
    );

    // Installed already: both are updated (Claude Code caches the plugin).
    std::fs::remove_file(root.join("claude-calls")).unwrap();
    std::fs::write(
        root.join("markets.json"),
        format!(
            r#"[{{"name":"babysit","source":"directory","path":"{}"}}]"#,
            dir.display()
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("plugins.json"),
        r#"[{"id":"babysit@babysit","scope":"user"}]"#,
    )
    .unwrap();
    std::fs::write(dir.join("hooks/stale.json"), "x").unwrap();
    let out = json(&babysit(
        &root,
        Some(&claude),
        &["plugin", "install", "claude", "--json"],
    ));
    assert_eq!(out["removed"], serde_json::json!(["hooks/stale.json"]));
    assert_eq!(
        calls(&root),
        vec![
            "plugin marketplace list --json",
            "plugin marketplace update babysit",
            "plugin list --json",
            "plugin update babysit@babysit --scope user",
        ]
    );

    // Uninstall unregisters both and deletes the files.
    std::fs::remove_file(root.join("claude-calls")).unwrap();
    let out = json(&babysit(
        &root,
        Some(&claude),
        &["plugin", "uninstall", "claude", "--json"],
    ));
    assert_eq!(out["uninstalled"], true);
    assert_eq!(out["removed_marketplace"], true);
    assert!(!dir.exists());
    assert_eq!(
        calls(&root),
        vec![
            "plugin list --json",
            "plugin uninstall babysit@babysit --scope user",
            "plugin marketplace list --json",
            "plugin marketplace remove babysit",
        ]
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn claude_install_refuses_a_foreign_babysit_marketplace() {
    let root = temp_root("claude-foreign");
    let claude = fake_claude(
        &root,
        r#"[{"name":"babysit","source":"github","repo":"someone/babysit"}]"#,
        "[]",
    );
    let out = babysit(&root, Some(&claude), &["plugin", "install", "claude"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("someone/babysit"));
    assert_eq!(calls(&root), vec!["plugin marketplace list --json"]);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn claude_install_without_claude_prints_the_commands() {
    let root = temp_root("claude-missing");
    let out = json(&babysit(
        &root,
        None,
        &["plugin", "install", "claude", "--json"],
    ));
    assert_eq!(out["claude"]["found"], false);
    assert!(
        out["claude"]["command"]
            .as_str()
            .unwrap()
            .contains("claude plugin install babysit@babysit")
    );
    assert!(root.join(".babysit/claude/hooks/hooks.json").is_file());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn path_and_list_cover_every_integration() {
    let root = temp_root("list");
    for (name, sub) in [("pi", "pi"), ("claude", "claude")] {
        let out = babysit(&root, None, &["plugin", "path", name]);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            root.join(".babysit").join(sub).to_string_lossy()
        );
    }
    json(&babysit(
        &root,
        None,
        &["plugin", "install", "pi", "--files-only", "--json"],
    ));
    let rows = json(&babysit(&root, None, &["plugin", "list", "--json"]));
    assert_eq!(rows[0]["name"], "pi");
    assert_eq!(rows[0]["installed"], true);
    assert_eq!(rows[0]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(rows[1]["name"], "claude");
    assert_eq!(rows[1]["installed"], false);
    assert_eq!(rows[1]["version"], Value::Null);
    json(&babysit(
        &root,
        None,
        &["plugin", "install", "claude", "--files-only", "--json"],
    ));
    let rows = json(&babysit(&root, None, &["plugin", "list", "--json"]));
    assert_eq!(rows[1]["version"], env!("CARGO_PKG_VERSION"));
    // The old form stays as a hidden alias.
    let out = babysit(&root, None, &["pi", "path"]);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        root.join(".babysit/pi").to_string_lossy()
    );
    let help = String::from_utf8_lossy(&babysit(&root, None, &["--help"]).stdout).into_owned();
    assert!(help.contains("plugin"));
    assert!(!help.lines().any(|l| l.trim_start().starts_with("pi ")));
    assert!(!help.lines().any(|l| l.trim_start().starts_with("claude ")));
    std::fs::remove_dir_all(&root).unwrap();
}
