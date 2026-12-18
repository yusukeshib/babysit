//! `babysit plugin install claude`: install the babysit plugin for Claude
//! Code that ships inside this binary.
//!
//! The plugin's files live in `claude/` of this repository (the bundles in
//! `claude/dist/` are built by `claude/build.ts` and committed, so building
//! babysit needs no bun or node) and are embedded at build time. Install
//! writes them to `<root>/claude/`, which is also a one-plugin marketplace,
//! and registers it with Claude Code: `claude plugin marketplace add <dir>`
//! (or `marketplace update babysit` when already added), then
//! `claude plugin install babysit@babysit` (or `plugin update`). Claude Code
//! copies an installed plugin into its own cache, so `babysit upgrade` runs
//! the whole install again, not only the file rewrite.

use crate::Babysit;
use crate::plugin::{File, RemoveReport, emit, executable, remove_files, shell_quote, write_files};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

macro_rules! file {
    ($name:literal) => {
        ($name, include_str!(concat!("../claude/", $name)), false)
    };
}

/// The plugin's runtime files: package.json `files` plus package.json itself.
pub const FILES: &[File] = &[
    file!(".claude-plugin/plugin.json"),
    file!(".claude-plugin/marketplace.json"),
    file!(".mcp.json"),
    file!("hooks/hooks.json"),
    file!("skills/babysit/SKILL.md"),
    file!("dist/mcp-server.mjs"),
    file!("dist/hook.mjs"),
    file!("README.md"),
    file!("LICENSE"),
    file!("package.json"),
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
        for manifest in [
            include_str!("../claude/package.json"),
            include_str!("../claude/.claude-plugin/plugin.json"),
        ] {
            assert_eq!(
                json(manifest)["version"].as_str(),
                Some(env!("CARGO_PKG_VERSION")),
                "claude/package.json and claude/.claude-plugin/plugin.json versions must equal Cargo.toml's; bump all"
            );
        }
    }

    #[test]
    fn embedded_files_match_package_files() {
        let package = json(include_str!("../claude/package.json"));
        let mut expected: Vec<String> = package["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap().to_string())
            .collect();
        expected.push("package.json".into());
        expected.sort();
        let mut embedded: Vec<String> = FILES.iter().map(|(n, _, _)| n.to_string()).collect();
        embedded.sort();
        assert_eq!(embedded, expected);
    }

    #[test]
    fn marketplace_and_plugin_names_match_the_manifests() {
        let market = json(include_str!("../claude/.claude-plugin/marketplace.json"));
        let plugin = json(include_str!("../claude/.claude-plugin/plugin.json"));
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
