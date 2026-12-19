//! `babysit plugin install claude`: install the babysit plugin for Claude
//! Code that ships inside this binary.
//!
//! The plugin's files live in `claude/` of this repository and are embedded
//! at build time. Its MCP server and hooks are hidden subcommands of this
//! binary (`babysit claude mcp`, `babysit claude hook <Event>`, `babysit
//! claude reap`, `babysit claude widget`), found as `babysit` on the PATH
//! Claude Code runs them with; its one code file, the session band's hooks
//! module, runs inside Claude Code. So a host needs only `claude` and babysit. Install
//! writes them to `<root>/claude/`, which is also a one-plugin marketplace,
//! and registers it with Claude Code: `claude plugin marketplace add <dir>`
//! (or `marketplace update babysit` when already added), then
//! `claude plugin install babysit@babysit` (or `plugin update`). Claude Code
//! copies an installed plugin into its own cache, so `babysit upgrade` runs
//! the whole install again, not only the file rewrite.

pub mod bs;
pub mod guard;
pub mod hook;
pub mod limits;
pub mod mcp;
pub mod state;
pub mod stream;
pub mod tools;
pub mod util;
pub mod widget;

use crate::Babysit;
use crate::plugin::{File, RemoveReport, emit, executable, remove_files, shell_quote, write_files};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

macro_rules! file {
    ($name:literal) => {
        ($name, include_str!(concat!("../../claude/", $name)), false)
    };
}

/// The plugin's files.
pub const FILES: &[File] = &[
    file!(".claude-plugin/plugin.json"),
    file!(".claude-plugin/marketplace.json"),
    file!(".mcp.json"),
    file!("hooks/hooks.json"),
    file!("hooks/register.tsx"),
    file!("types/index.d.ts"),
    file!("skills/babysit/SKILL.md"),
    file!("README.md"),
    file!("LICENSE"),
];

/// Environment variable overriding the `claude` executable (used by tests).
pub const CLAUDE_ENV: &str = "BABYSIT_CLAUDE";

/// The marketplace and plugin names (`.claude-plugin/marketplace.json`).
pub const MARKETPLACE: &str = "babysit";
pub const PLUGIN_ID: &str = "babysit@babysit";

pub fn claude_executable() -> Option<PathBuf> {
    executable(CLAUDE_ENV, "claude")
}

fn run_claude(claude: &Path, dir: &Path, args: &[&str]) -> Result<std::process::Output> {
    // Run from the plugin dir so no project settings of the caller's cwd
    // apply (registration is in user scope).
    let cwd = if dir.is_dir() { dir } else { Path::new("/") };
    Command::new(claude)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {}", claude.display()))
}

fn checked(claude: &Path, dir: &Path, args: &[&str]) -> Result<std::process::Output> {
    let output = run_claude(claude, dir, args)?;
    if !output.status.success() {
        bail!(
            "`claude {}` failed ({}): {}{}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim(),
            String::from_utf8_lossy(&output.stdout).trim()
        );
    }
    Ok(output)
}

fn json_list(claude: &Path, dir: &Path, args: &[&str]) -> Result<Vec<serde_json::Value>> {
    let output = checked(claude, dir, args)?;
    let text = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(text.trim())
        .with_context(|| format!("parsing the output of `claude {}`", args.join(" ")))
}

/// Where the `babysit` marketplace Claude Code knows points.
#[derive(Debug, PartialEq, Eq)]
pub enum Marketplace {
    Missing,
    Ours,
    /// A marketplace of that name from somewhere else (its source text).
    Other(String),
}

pub fn find_marketplace(list: &[serde_json::Value], dir: &Path) -> Marketplace {
    let canonical = std::fs::canonicalize(dir).ok();
    let Some(entry) = list.iter().find(|m| m["name"] == MARKETPLACE) else {
        return Marketplace::Missing;
    };
    let path = entry["path"]
        .as_str()
        .or_else(|| entry["installLocation"].as_str())
        .map(|p| Path::new(p.trim_end_matches('/')));
    match path {
        Some(p) if p == dir || canonical.as_deref() == Some(p) => Marketplace::Ours,
        _ => Marketplace::Other(
            entry["path"]
                .as_str()
                .or_else(|| entry["repo"].as_str())
                .or_else(|| entry["url"].as_str())
                .unwrap_or("unknown source")
                .to_string(),
        ),
    }
}

/// Whether the plugin is installed in user scope.
pub fn plugin_installed(list: &[serde_json::Value]) -> bool {
    list.iter()
        .any(|p| p["id"] == PLUGIN_ID && p["scope"].as_str().is_none_or(|s| s == "user"))
}

fn commands(dir_text: &str) -> String {
    format!(
        "claude plugin marketplace add {}\n  claude plugin install {PLUGIN_ID}",
        shell_quote(dir_text)
    )
}

/// `babysit plugin install claude [--files-only]`.
pub fn install(bs: &Babysit, files_only: bool, json: bool) -> Result<()> {
    let dir = bs.claude_dir();
    let report = write_files(&dir, FILES)?;
    let dir_text = dir.to_string_lossy().into_owned();
    let mut human = vec![format!(
        "babysit Claude Code plugin {} written to {}",
        env!("CARGO_PKG_VERSION"),
        dir.display()
    )];
    for name in &report.removed {
        human.push(format!("removed stale file {name}"));
    }
    let mut data = serde_json::json!({
        "dir": dir_text,
        "version": env!("CARGO_PKG_VERSION"),
        "written": report.written,
        "removed": report.removed,
    });
    if files_only {
        human.push(
            "Claude Code runs its cached copy until `babysit plugin install claude` updates it."
                .into(),
        );
        return emit(json, data, &human);
    }
    let Some(claude) = claude_executable() else {
        human.push(format!(
            "`claude` was not found on PATH; register the plugin with:\n  {}",
            commands(&dir_text)
        ));
        data["claude"] = serde_json::json!({ "found": false, "command": commands(&dir_text) });
        return emit(json, data, &human);
    };
    let markets = json_list(&claude, &dir, &["plugin", "marketplace", "list", "--json"])?;
    let marketplace = match find_marketplace(&markets, &dir) {
        Marketplace::Other(source) => bail!(
            "Claude Code already has a marketplace named `{MARKETPLACE}` from {source}; remove it (`claude plugin marketplace remove {MARKETPLACE}`) and run this again"
        ),
        Marketplace::Ours => {
            checked(
                &claude,
                &dir,
                &["plugin", "marketplace", "update", MARKETPLACE],
            )?;
            human.push(format!("updated the `{MARKETPLACE}` marketplace"));
            "updated"
        }
        Marketplace::Missing => {
            checked(
                &claude,
                &dir,
                &["plugin", "marketplace", "add", &dir_text, "--scope", "user"],
            )?;
            human.push(format!(
                "added the `{MARKETPLACE}` marketplace ({})",
                dir.display()
            ));
            "added"
        }
    };
    let plugins = json_list(&claude, &dir, &["plugin", "list", "--json"])?;
    let plugin = if plugin_installed(&plugins) {
        checked(
            &claude,
            &dir,
            &["plugin", "update", PLUGIN_ID, "--scope", "user"],
        )?;
        human.push(format!("updated {PLUGIN_ID} in Claude Code"));
        "updated"
    } else {
        checked(
            &claude,
            &dir,
            &["plugin", "install", PLUGIN_ID, "--scope", "user"],
        )?;
        human.push(format!("installed {PLUGIN_ID} in Claude Code"));
        "installed"
    };
    human.push("Restart Claude Code sessions to load it.".into());
    data["claude"] = serde_json::json!({
        "found": true,
        "marketplace": marketplace,
        "plugin": plugin,
    });
    emit(json, data, &human)
}

/// `babysit plugin uninstall claude`: uninstall the plugin and its
/// marketplace from Claude Code and delete the files.
pub fn uninstall(bs: &Babysit, json: bool) -> Result<()> {
    let dir = bs.claude_dir();
    let dir_text = dir.to_string_lossy().into_owned();
    let mut human = Vec::new();
    let mut uninstalled = false;
    let mut removed_marketplace = false;
    let claude = claude_executable();
    match &claude {
        Some(claude) => {
            let plugins = json_list(claude, &dir, &["plugin", "list", "--json"])?;
            if plugin_installed(&plugins) {
                checked(claude, &dir, &["plugin", "uninstall", PLUGIN_ID, "--scope", "user"])?;
                uninstalled = true;
                human.push(format!("uninstalled {PLUGIN_ID} from Claude Code"));
            }
            let markets = json_list(claude, &dir, &["plugin", "marketplace", "list", "--json"])?;
            if find_marketplace(&markets, &dir) == Marketplace::Ours {
                checked(claude, &dir, &["plugin", "marketplace", "remove", MARKETPLACE])?;
                removed_marketplace = true;
                human.push(format!("removed the `{MARKETPLACE}` marketplace"));
            }
        }
        None => human.push(format!(
            "`claude` was not found on PATH; if Claude Code still lists the plugin, run:\n  claude plugin uninstall {PLUGIN_ID}\n  claude plugin marketplace remove {MARKETPLACE}"
        )),
    }
    let existed = dir.is_dir();
    let RemoveReport {
        removed,
        kept,
        removed_dir,
    } = remove_files(&dir, FILES)?;
    if !existed {
        human.push(format!("{} does not exist", dir.display()));
    } else if removed_dir {
        human.push(format!("removed {}", dir.display()));
    } else {
        human.push(format!(
            "removed the plugin files; left {} in place: {}",
            dir.display(),
            kept.join(", ")
        ));
    }
    emit(
        json,
        serde_json::json!({
            "dir": dir_text,
            "claude_found": claude.is_some(),
            "uninstalled": uninstalled,
            "removed_marketplace": removed_marketplace,
            "removed": removed,
            "kept": kept,
        }),
        &human,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(text: &str) -> serde_json::Value {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn versions_match_the_crate() {
        assert_eq!(
            json(include_str!("../../claude/.claude-plugin/plugin.json"))["version"].as_str(),
            Some(env!("CARGO_PKG_VERSION")),
            "claude/.claude-plugin/plugin.json's version must equal Cargo.toml's; bump both"
        );
    }

    #[test]
    fn every_file_in_claude_dir_is_embedded() {
        fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                // The hooks module's tests (`claude plugin test claude`) are
                // not installed.
                if path == base.join("tests") {
                    continue;
                }
                if path.is_dir() {
                    walk(&path, base, out);
                } else {
                    out.push(
                        path.strip_prefix(base)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
            }
        }
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("claude");
        let mut found = Vec::new();
        walk(&base, &base, &mut found);
        found.sort();
        let mut embedded: Vec<String> = FILES.iter().map(|(n, _, _)| n.to_string()).collect();
        embedded.sort();
        assert_eq!(embedded, found);
    }

    /// The plugin runs nothing but `babysit claude ...` subcommands that exist.
    #[test]
    fn hooks_and_mcp_server_run_babysit_subcommands() {
        let mcp = json(include_str!("../../claude/.mcp.json"));
        assert_eq!(mcp["mcpServers"]["babysit"]["command"], "babysit");
        assert_eq!(mcp["mcpServers"]["babysit"]["args"][0], "claude");
        assert_eq!(mcp["mcpServers"]["babysit"]["args"][1], "mcp");
        let hooks = include_str!("../../claude/hooks/hooks.json");
        let hooks = json(hooks);
        let mut events = Vec::new();
        for groups in hooks["hooks"].as_object().unwrap().values() {
            for group in groups.as_array().unwrap() {
                for hook in group["hooks"].as_array().unwrap() {
                    let command = hook["command"].as_str().unwrap();
                    let (_, event) = command
                        .split_once("exec babysit claude hook ")
                        .unwrap_or_else(|| panic!("{command}"));
                    assert!(hook::EVENTS.contains(&event), "{event}");
                    events.push(event.to_string());
                }
            }
        }
        events.sort();
        // The hooks module draws the session band from `babysit claude widget`.
        assert_eq!(hooks["modules"], serde_json::json!(["./register.tsx"]));
        assert!(
            include_str!("../../claude/hooks/register.tsx")
                .contains("['babysit', 'claude', 'widget']")
        );
        let mut all: Vec<String> = hook::EVENTS.iter().map(|e| e.to_string()).collect();
        all.sort();
        assert_eq!(events, all);
    }

    #[test]
    fn marketplace_and_plugin_names_match_the_manifests() {
        let market = json(include_str!("../../claude/.claude-plugin/marketplace.json"));
        let plugin = json(include_str!("../../claude/.claude-plugin/plugin.json"));
        assert_eq!(market["name"], MARKETPLACE);
        assert_eq!(
            format!("{}@{}", plugin["name"].as_str().unwrap(), MARKETPLACE),
            PLUGIN_ID
        );
        assert_eq!(market["plugins"][0]["name"], plugin["name"]);
    }

    #[test]
    fn find_marketplace_and_plugin() {
        let dir = Path::new("/home/u/.babysit/claude");
        let list = |text: &str| json(text).as_array().unwrap().clone();
        assert_eq!(find_marketplace(&[], dir), Marketplace::Missing);
        assert_eq!(
            find_marketplace(
                &list(
                    r#"[{"name":"babysit","source":"directory","path":"/home/u/.babysit/claude"}]"#
                ),
                dir
            ),
            Marketplace::Ours
        );
        assert_eq!(
            find_marketplace(
                &list(r#"[{"name":"babysit","source":"github","repo":"x/y"}]"#),
                dir
            ),
            Marketplace::Other("x/y".into())
        );
        assert!(plugin_installed(&list(
            r#"[{"id":"babysit@babysit","scope":"user"}]"#
        )));
        assert!(!plugin_installed(&list(
            r#"[{"id":"babysit@babysit","scope":"project"}]"#
        )));
        assert!(!plugin_installed(&list(
            r#"[{"id":"fml@local","scope":"user"}]"#
        )));
    }
}
