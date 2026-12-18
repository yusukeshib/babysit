//! `babysit plugin`: install the agent integrations that ship inside this
//! binary. "Plugin" is the umbrella term; pi calls its kind an extension.
//!
//! Every integration is a set of files embedded at build time (so it is always
//! the same version as the binary), written atomically to `<root>/<name>/`,
//! and then registered with its agent. Only registration differs per
//! integration (`crate::pi`, `crate::claude`); writing, pruning, listing and
//! the refresh after `babysit upgrade` are shared here.

use crate::Babysit;
use anyhow::{Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// One embedded file: path relative to the install dir (may contain `/`),
/// contents, and whether it is executable.
pub type File = (&'static str, &'static str, bool);

/// An agent integration shipped with this binary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Integration {
    /// pi-babysit, the pi extension
    Pi,
    /// The babysit plugin for Claude Code
    Claude,
}

impl Integration {
    pub const ALL: [Integration; 2] = [Integration::Pi, Integration::Claude];

    pub fn name(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::Claude => "claude",
        }
    }

    /// What the agent calls it, for messages.
    pub fn label(self) -> &'static str {
        match self {
            Self::Pi => "the pi extension",
            Self::Claude => "the Claude Code plugin",
        }
    }

    pub fn dir(self, bs: &Babysit) -> PathBuf {
        match self {
            Self::Pi => bs.pi_dir(),
            Self::Claude => bs.claude_dir(),
        }
    }

    pub fn files(self) -> &'static [File] {
        match self {
            Self::Pi => crate::pi::FILES,
            Self::Claude => crate::claude::FILES,
        }
    }

    pub fn install(self, bs: &Babysit, files_only: bool, json: bool) -> Result<()> {
        match self {
            Self::Pi => crate::pi::install(bs, files_only, json),
            Self::Claude => crate::claude::install(bs, files_only, json),
        }
    }

    pub fn uninstall(self, bs: &Babysit, json: bool) -> Result<()> {
        match self {
            Self::Pi => crate::pi::uninstall(bs, json),
            Self::Claude => crate::claude::uninstall(bs, json),
        }
    }

    /// The arguments `babysit upgrade` runs the new binary with. pi loads the
    /// files from the dir, so rewriting them is enough; Claude Code copies an
    /// installed plugin into its own cache, so the plugin must be updated
    /// there too.
    fn refresh_args(self) -> &'static [&'static str] {
        match self {
            Self::Pi => &["plugin", "install", "pi", "--files-only"],
            Self::Claude => &["plugin", "install", "claude"],
        }
    }
}

/// Prefix of the temporary files written before the atomic rename.
const TMP_PREFIX: &str = ".babysit-tmp-";

/// Result of writing the embedded files.
#[derive(Debug, Default, serde::Serialize)]
pub struct WriteReport {
    pub written: Vec<String>,
    pub removed: Vec<String>,
}

/// Write every file into `dir` atomically (temp file + rename), then remove
/// other regular files from the directories the set writes to (`dir` itself
/// and each parent directory of a shipped file). Other subdirectories and
/// symlinks are left alone; nothing outside `dir` is touched.
pub fn write_files(dir: &Path, files: &[File]) -> Result<WriteReport> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut report = WriteReport::default();
    for (name, contents, executable) in files {
        let target = dir.join(name);
        let parent = target.parent().unwrap_or(dir);
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
        let base = Path::new(name)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        let tmp = parent.join(format!("{TMP_PREFIX}{}-{base}", std::process::id()));
        let result = (|| -> Result<()> {
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(contents.as_bytes())?;
            let mode = if *executable { 0o755 } else { 0o644 };
            file.set_permissions(std::fs::Permissions::from_mode(mode))?;
            file.sync_all()?;
            std::fs::rename(&tmp, &target)?;
            Ok(())
        })();
        if let Err(err) = result {
            let _ = std::fs::remove_file(&tmp);
            return Err(err.context(format!("writing {}", target.display())));
        }
        report.written.push((*name).to_string());
    }
    let mut managed: Vec<&str> = files
        .iter()
        .map(|(name, _, _)| name.rsplit_once('/').map_or("", |(parent, _)| parent))
        .collect();
    managed.sort();
    managed.dedup();
    for sub in managed {
        let sub_dir = dir.join(sub);
        for entry in
            std::fs::read_dir(&sub_dir).with_context(|| format!("reading {}", sub_dir.display()))?
        {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let file_name = entry.file_name().to_string_lossy().into_owned();
            let rel = if sub.is_empty() {
                file_name.clone()
            } else {
                format!("{sub}/{file_name}")
            };
            if files.iter().any(|(known, _, _)| *known == rel) {
                continue;
            }
            // Another install may be writing right now; only clean up temp
            // files left by a crash.
            if file_name.starts_with(TMP_PREFIX) && !is_stale(&entry) {
                continue;
            }
            std::fs::remove_file(entry.path())
                .with_context(|| format!("removing {}", entry.path().display()))?;
            report.removed.push(rel);
        }
    }
    report.removed.sort();
    Ok(report)
}

fn is_stale(entry: &std::fs::DirEntry) -> bool {
    entry
        .metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age > std::time::Duration::from_secs(600))
}

/// Result of removing an installed file set.
#[derive(Debug, Default, serde::Serialize)]
pub struct RemoveReport {
    pub removed: Vec<String>,
    pub kept: Vec<String>,
    /// Whether `dir` itself is gone.
    pub removed_dir: bool,
}

/// Remove the regular files in the directories `files` writes to, then those
/// directories when they are empty. Anything else (other subdirectories,
/// symlinks) is kept and reported.
pub fn remove_files(dir: &Path, files: &[File]) -> Result<RemoveReport> {
    let mut report = RemoveReport::default();
    if !dir.is_dir() {
        return Ok(report);
    }
    let mut managed: Vec<&str> = files
        .iter()
        .map(|(name, _, _)| name.rsplit_once('/').map_or("", |(parent, _)| parent))
        .collect();
    managed.sort();
    managed.dedup();
    // Deepest first, so a directory is empty before its parent is checked.
    managed.sort_by_key(|sub| {
        std::cmp::Reverse(sub.matches('/').count() + usize::from(!sub.is_empty()))
    });
    for sub in managed {
        let sub_dir = dir.join(sub);
        if !sub_dir.is_dir() {
            continue;
        }
        for entry in std::fs::read_dir(&sub_dir)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                std::fs::remove_file(entry.path())
                    .with_context(|| format!("removing {}", entry.path().display()))?;
                let name = entry.file_name().to_string_lossy().into_owned();
                report.removed.push(if sub.is_empty() {
                    name
                } else {
                    format!("{sub}/{name}")
                });
            }
        }
        // Remove the now empty parents of this dir up to (excluding) `dir`.
        let mut current = sub_dir.clone();
        while current != dir && std::fs::remove_dir(&current).is_ok() {
            current = match current.parent() {
                Some(parent) => parent.to_path_buf(),
                None => break,
            };
        }
    }
    for entry in std::fs::read_dir(dir)? {
        report
            .kept
            .push(entry?.file_name().to_string_lossy().into_owned());
    }
    if report.kept.is_empty() {
        std::fs::remove_dir(dir).with_context(|| format!("removing {}", dir.display()))?;
        report.removed_dir = true;
    }
    report.removed.sort();
    report.kept.sort();
    Ok(report)
}

/// An agent executable: `$<env>` when set (a path, or a name looked up on
/// `$PATH`), else `name` from `$PATH`.
pub fn executable(env: &str, name: &str) -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os(env).filter(|v| !v.is_empty()) {
        let explicit = PathBuf::from(explicit);
        return if explicit.components().count() > 1 {
            explicit.is_file().then_some(explicit)
        } else {
            find_in_path(explicit.as_os_str())
        };
    }
    find_in_path(name.as_ref())
}

fn find_in_path(name: &std::ffi::OsStr) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| {
            candidate
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

pub fn shell_quote(text: &str) -> String {
    if !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-~+=:@".contains(&b))
    {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

pub fn emit(json: bool, data: serde_json::Value, human: &[String]) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(&data)?);
    } else {
        for line in human {
            println!("{line}");
        }
    }
    Ok(())
}

/// The version of the installed files: `version` of the installed
/// `package.json` (pi) or `.claude-plugin/plugin.json` (Claude Code).
fn installed_version(dir: &Path) -> Option<String> {
    ["package.json", ".claude-plugin/plugin.json"]
        .iter()
        .find_map(|manifest| {
            let text = std::fs::read_to_string(dir.join(manifest)).ok()?;
            let value: serde_json::Value = serde_json::from_str(&text).ok()?;
            value["version"].as_str().map(String::from)
        })
}

/// `babysit plugin list`: each integration, whether its files are installed,
/// their version, and the directory. Registration with the agent is not
/// queried (that runs the agent's CLI); `install` reports and repairs it.
pub fn list(bs: &Babysit, json: bool) -> Result<()> {
    let rows: Vec<serde_json::Value> = Integration::ALL
        .iter()
        .map(|integration| {
            let dir = integration.dir(bs);
            let version = installed_version(&dir);
            serde_json::json!({
                "name": integration.name(),
                "installed": dir.is_dir(),
                "version": version,
                "dir": dir.to_string_lossy(),
            })
        })
        .collect();
    if json {
        println!("{}", serde_json::to_string(&rows)?);
        return Ok(());
    }
    println!(
        "{:<8} {:<14} {:<10} DIRECTORY",
        "PLUGIN", "STATUS", "VERSION"
    );
    for row in &rows {
        let status = if row["installed"] == true {
            "installed"
        } else {
            "not installed"
        };
        println!(
            "{:<8} {:<14} {:<10} {}",
            row["name"].as_str().unwrap_or_default(),
            status,
            row["version"].as_str().unwrap_or("-"),
            row["dir"].as_str().unwrap_or_default()
        );
    }
    println!("(this binary ships {})", env!("CARGO_PKG_VERSION"));
    Ok(())
}

/// Outcome of refreshing one integration after `babysit upgrade`.
#[derive(Debug, PartialEq, Eq)]
pub enum Refresh {
    /// Its directory does not exist: it was never installed.
    NotInstalled,
    Updated,
    Failed(String),
}

/// After `babysit upgrade` replaced the binary at `exe`, let the NEW binary
/// refresh every installed integration.
pub fn refresh_after_upgrade(bs: &Babysit, exe: &Path) -> Vec<(Integration, Refresh)> {
    Integration::ALL
        .iter()
        .map(|&integration| (integration, refresh_one(bs, exe, integration)))
        .collect()
}

fn refresh_one(bs: &Babysit, exe: &Path, integration: Integration) -> Refresh {
    if !integration.dir(bs).is_dir() {
        return Refresh::NotInstalled;
    }
    match Command::new(exe)
        .args(integration.refresh_args())
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => Refresh::Updated,
        Ok(output) => Refresh::Failed(format!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        Err(err) => Refresh::Failed(err.to_string()),
    }
}

/// The command a user runs to retry a failed refresh.
pub fn refresh_command(integration: Integration) -> String {
    format!("babysit {}", integration.refresh_args().join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SET: &[File] = &[
        ("index.ts", "new", false),
        ("dist/a.mjs", "a", false),
        ("libexec/pi", "#!/bin/sh\n", true),
    ];

    #[test]
    fn write_files_replaces_and_prunes_only_managed_dirs() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("babysit-plugin-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::create_dir_all(dir.join("dist")).unwrap();
        std::fs::write(dir.join("old.ts"), "x").unwrap();
        std::fs::write(dir.join("dist/old.mjs"), "x").unwrap();
        std::fs::write(dir.join("index.ts"), "stale").unwrap();
        std::fs::write(dir.join("sub/keep"), "x").unwrap();
        let report = write_files(&dir, SET).unwrap();
        assert_eq!(
            report.removed,
            vec!["dist/old.mjs".to_string(), "old.ts".to_string()]
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("index.ts")).unwrap(),
            "new"
        );
        let mode = std::fs::metadata(dir.join("libexec/pi"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
        assert!(dir.join("sub/keep").exists());

        let removed = remove_files(&dir, SET).unwrap();
        assert_eq!(removed.removed.len(), 3);
        assert_eq!(removed.kept, vec!["sub".to_string()]);
        assert!(!dir.join("dist").exists() && !dir.join("libexec").exists());
        std::fs::remove_dir_all(dir.join("sub")).unwrap();
        write_files(&dir, SET).unwrap();
        assert!(remove_files(&dir, SET).unwrap().removed_dir);
        assert!(!dir.exists());
    }

    #[test]
    fn refresh_after_upgrade_only_runs_installed_integrations() {
        use std::os::unix::fs::PermissionsExt;
        let root =
            std::env::temp_dir().join(format!("babysit-plugin-refresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let bs = Babysit::new(&root);
        let marker = root.join("ran");
        let exe = root.join("fake-babysit");
        std::fs::write(
            &exe,
            format!("#!/bin/sh\necho \"$@\" >> '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        let results = refresh_after_upgrade(&bs, &exe);
        assert!(results.iter().all(|(_, r)| *r == Refresh::NotInstalled));
        assert!(
            !marker.exists(),
            "nothing runs without an installed integration"
        );

        std::fs::create_dir_all(bs.pi_dir()).unwrap();
        std::fs::create_dir_all(bs.claude_dir()).unwrap();
        let results = refresh_after_upgrade(&bs, &exe);
        assert!(results.iter().all(|(_, r)| *r == Refresh::Updated));
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            "plugin install pi --files-only\nplugin install claude\n"
        );

        std::fs::write(&exe, "#!/bin/sh\necho boom >&2\nexit 3\n").unwrap();
        assert!(matches!(
            &refresh_after_upgrade(&bs, &exe)[0].1,
            Refresh::Failed(msg) if msg.contains("boom")
        ));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
