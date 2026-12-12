//! `babysit pi`: install the pi extension (pi-babysit) that ships inside this
//! binary.
//!
//! The extension's runtime files live in `pi/` of this repository and are
//! embedded at build time, so the extension is always the same version as the
//! binary. `babysit pi install` writes them to `<root>/pi/` and registers that
//! directory with pi (`pi install <dir>`), replacing the old npm package
//! entry. The extension itself runs `babysit pi install --files-only` when it
//! notices that its version differs from the binary's, and `babysit upgrade`
//! does the same after replacing the binary.

use crate::Babysit;
use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The extension's runtime files: package.json `files` plus package.json
/// itself, as (path relative to the install dir, contents).
pub const FILES: &[(&str, &str)] = &[
    ("index.ts", include_str!("../pi/index.ts")),
    (
        "registry-channel.ts",
        include_str!("../pi/registry-channel.ts"),
    ),
    ("agents.ts", include_str!("../pi/agents.ts")),
    ("self-reap.ts", include_str!("../pi/self-reap.ts")),
    ("format-stream.mjs", include_str!("../pi/format-stream.mjs")),
    ("gc.mjs", include_str!("../pi/gc.mjs")),
    ("gc.d.mts", include_str!("../pi/gc.d.mts")),
    ("README.md", include_str!("../pi/README.md")),
    ("LICENSE", include_str!("../pi/LICENSE")),
    ("package.json", include_str!("../pi/package.json")),
];

/// The npm package the extension used to be distributed as. `pi install`
/// removes it so the old copy does not load next to the local one.
pub const NPM_SOURCE: &str = "npm:@yusukeshib/pi-babysit";

/// Environment variable overriding the `pi` executable (used by tests).
pub const PI_ENV: &str = "BABYSIT_PI";

/// Prefix of the temporary files written before the atomic rename.
const TMP_PREFIX: &str = ".babysit-tmp-";

/// Result of writing the embedded files.
#[derive(Debug, Default, serde::Serialize)]
pub struct WriteReport {
    pub written: Vec<String>,
    pub removed: Vec<String>,
}

/// Write every embedded file into `dir` atomically (temp file + rename) and
/// remove other regular files at the top level of `dir`. Subdirectories and
/// symlinks are left alone; nothing outside `dir` is touched.
pub fn write_files(dir: &Path) -> Result<WriteReport> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut report = WriteReport::default();
    for (name, contents) in FILES {
        let target = dir.join(name);
        let tmp = dir.join(format!("{TMP_PREFIX}{}-{name}", std::process::id()));
        let result = (|| -> Result<()> {
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(contents.as_bytes())?;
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
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if FILES.iter().any(|(known, _)| *known == name) {
            continue;
        }
        // Another install may be writing right now (several pi sessions can
        // self-update at once); only clean up temp files left by a crash.
        if name.starts_with(TMP_PREFIX) && !is_stale(&entry) {
            continue;
        }
        std::fs::remove_file(entry.path())
            .with_context(|| format!("removing {}", entry.path().display()))?;
        report.removed.push(name);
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

/// The `pi` executable: `$BABYSIT_PI` when set, else `pi` from `$PATH`.
pub fn pi_executable() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os(PI_ENV).filter(|v| !v.is_empty()) {
        let explicit = PathBuf::from(explicit);
        return if explicit.components().count() > 1 {
            explicit.is_file().then_some(explicit)
        } else {
            find_in_path(explicit.as_os_str())
        };
    }
    find_in_path("pi".as_ref())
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

/// What `pi list` reports about the extension (user scope only; that is the
/// scope `pi install`/`pi remove` without `-l` change).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Listed {
    pub npm: bool,
    pub dir: bool,
}

/// Parse `pi list` output. Sources are indented two spaces, the resolved
/// install path of each source four spaces, under a `User packages:` heading.
/// A local source whose directory is missing has no resolved path; its
/// source is relative to pi's agent directory.
pub fn parse_list(output: &str, dir: &Path) -> Listed {
    parse_list_in(output, dir, pi_agent_dir().as_deref())
}

/// pi's config directory, which relative user-scope sources are relative
/// to: `$PI_CODING_AGENT_DIR`, else `~/.pi/agent`.
fn pi_agent_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("PI_CODING_AGENT_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(".pi/agent"))
}

/// `path` with `.` and `..` components resolved without touching the file
/// system (the directory may not exist).
fn normalize_lexically(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn parse_list_in(output: &str, dir: &Path, agent_dir: Option<&Path>) -> Listed {
    let canonical = std::fs::canonicalize(dir).ok();
    let is_dir = |text: &str| {
        let path = Path::new(text.trim_end_matches('/'));
        let resolved = match agent_dir {
            Some(base) if path.is_relative() => normalize_lexically(&base.join(path)),
            _ => path.to_path_buf(),
        };
        [path, resolved.as_path()]
            .iter()
            .any(|p| *p == dir || canonical.as_deref() == Some(*p))
    };
    let plain = String::from_utf8_lossy(&strip_ansi_escapes::strip(output)).into_owned();
    let mut listed = Listed::default();
    let mut user = false;
    for line in plain.lines() {
        if !line.starts_with(' ') {
            user = line.trim() == "User packages:";
            continue;
        }
        if !user {
            continue;
        }
        let text = line.trim();
        let source = text.strip_suffix(" (filtered)").unwrap_or(text);
        if source == NPM_SOURCE
            || source
                .strip_prefix(NPM_SOURCE)
                .is_some_and(|rest| rest.starts_with('@'))
        {
            listed.npm = true;
        }
        if is_dir(source) {
            listed.dir = true;
        }
    }
    listed
}

fn run_pi(pi: &Path, dir: &Path, args: &[OsString]) -> Result<std::process::Output> {
    // Run from the extension dir: it has no `.pi/` of its own, so pi never
    // consults (or asks to trust) project-local settings of the caller's cwd.
    // Without the dir (deleted by hand, while pi still lists it), `/` has none
    // either.
    let cwd = if dir.is_dir() { dir } else { Path::new("/") };
    Command::new(pi)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {}", pi.display()))
}

fn pi_list(pi: &Path, dir: &Path) -> Result<Listed> {
    let output = run_pi(pi, dir, &["list".into()])?;
    if !output.status.success() {
        bail!(
            "`pi list` failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(parse_list(&String::from_utf8_lossy(&output.stdout), dir))
}

fn shell_quote(text: &str) -> String {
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

fn emit(json: bool, data: serde_json::Value, human: &[String]) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(&data)?);
    } else {
        for line in human {
            println!("{line}");
        }
    }
    Ok(())
}

/// `babysit pi install [--files-only]`.
pub fn install(bs: &Babysit, files_only: bool, json: bool) -> Result<()> {
    let dir = bs.pi_dir();
    let report = write_files(&dir)?;
    let dir_text = dir.to_string_lossy().into_owned();
    let mut human = vec![format!(
        "pi-babysit {} written to {}",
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
        return emit(json, data, &human);
    }
    let command = format!("pi install {}", shell_quote(&dir_text));
    let Some(pi) = pi_executable() else {
        human.push(format!(
            "`pi` was not found on PATH; register the extension with:\n  {command}"
        ));
        data["pi"] = serde_json::json!({ "found": false, "command": command });
        return emit(json, data, &human);
    };
    let listed = pi_list(&pi, &dir)?;
    let mut removed_npm = false;
    if listed.npm {
        let output = run_pi(&pi, &dir, &["remove".into(), NPM_SOURCE.into()])?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if output.status.success() {
            removed_npm = true;
            human.push(format!("removed the npm package {NPM_SOURCE} from pi"));
        } else if !stderr.contains("No matching package") {
            bail!(
                "`pi remove {NPM_SOURCE}` failed ({}): {}",
                output.status,
                stderr.trim()
            );
        }
    }
    if listed.dir {
        human.push("already registered with pi".into());
    } else {
        let output = run_pi(&pi, &dir, &["install".into(), dir.clone().into_os_string()])?;
        if !output.status.success() {
            bail!(
                "`{command}` failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        human.push(format!("registered with pi ({command})"));
    }
    human.push("Restart pi or run /reload in running sessions.".into());
    data["pi"] = serde_json::json!({
        "found": true,
        "removed_npm": removed_npm,
        "already_installed": listed.dir,
        "installed": !listed.dir,
    });
    emit(json, data, &human)
}

/// `babysit pi uninstall`: unregister the dir from pi and delete it.
pub fn uninstall(bs: &Babysit, json: bool) -> Result<()> {
    let dir = bs.pi_dir();
    let dir_text = dir.to_string_lossy().into_owned();
    let mut human = Vec::new();
    let mut unregistered = false;
    let pi = pi_executable();
    match &pi {
        // Also when the dir is gone: pi may still list it, and then warns
        // about the missing package on every start.
        Some(pi) => {
            if pi_list(pi, &dir)?.dir {
                let output = run_pi(pi, &dir, &["remove".into(), dir.clone().into_os_string()])?;
                if !output.status.success() {
                    bail!(
                        "`pi remove {}` failed ({}): {}",
                        shell_quote(&dir_text),
                        output.status,
                        String::from_utf8_lossy(&output.stderr).trim()
                    );
                }
                unregistered = true;
                human.push(format!("unregistered {} from pi", dir.display()));
            }
        }
        None => human.push(format!(
            "`pi` was not found on PATH; if pi still lists the extension, run:\n  pi remove {}",
            shell_quote(&dir_text)
        )),
    }
    let mut removed = Vec::new();
    let mut kept = Vec::new();
    if dir.is_dir() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type()?.is_file() {
                std::fs::remove_file(entry.path())
                    .with_context(|| format!("removing {}", entry.path().display()))?;
                removed.push(name);
            } else {
                kept.push(name);
            }
        }
        if kept.is_empty() {
            std::fs::remove_dir(&dir).with_context(|| format!("removing {}", dir.display()))?;
            human.push(format!("removed {}", dir.display()));
        } else {
            kept.sort();
            human.push(format!(
                "removed the extension files; left {} in place: {}",
                dir.display(),
                kept.join(", ")
            ));
        }
    } else {
        human.push(format!("{} does not exist", dir.display()));
    }
    removed.sort();
    emit(
        json,
        serde_json::json!({
            "dir": dir_text,
            "pi_found": pi.is_some(),
            "unregistered": unregistered,
            "removed": removed,
            "kept": kept,
        }),
        &human,
    )
}

/// Outcome of refreshing the extension after `babysit upgrade`.
#[derive(Debug, PartialEq, Eq)]
pub enum Refresh {
    /// `<root>/pi` does not exist: the extension was never installed.
    NotInstalled,
    Updated,
    Failed(String),
}

/// After `babysit upgrade` replaced the binary at `exe`, rewrite the
/// extension files with the NEW binary (`<exe> pi install --files-only`),
/// but only when the extension was installed.
pub fn refresh_after_upgrade(bs: &Babysit, exe: &Path) -> Refresh {
    if !bs.pi_dir().is_dir() {
        return Refresh::NotInstalled;
    }
    match Command::new(exe)
        .args(["pi", "install", "--files-only"])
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

#[cfg(test)]
mod tests {
    use super::*;

    fn package_json() -> serde_json::Value {
        serde_json::from_str(include_str!("../pi/package.json")).unwrap()
    }

    #[test]
    fn package_version_matches_the_crate() {
        assert_eq!(
            package_json()["version"].as_str(),
            Some(env!("CARGO_PKG_VERSION")),
            "pi/package.json version must equal Cargo.toml's; bump both"
        );
    }

    #[test]
    fn embedded_files_match_package_files() {
        let mut expected: Vec<String> = package_json()["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap().to_string())
            .collect();
        expected.push("package.json".into());
        expected.sort();
        let mut embedded: Vec<String> = FILES.iter().map(|(n, _)| n.to_string()).collect();
        embedded.sort();
        assert_eq!(embedded, expected);
    }

    #[test]
    fn parse_list_finds_npm_and_dir_entries_in_user_scope() {
        let dir = Path::new("/home/u/.babysit/pi");
        let out = "User packages:\n  npm:pi-web-access@0.x\n    /x/pi-web-access\n  npm:@yusukeshib/pi-babysit@0.x\n    /x/pi-babysit\n  ../../.babysit/pi\n    /home/u/.babysit/pi\n";
        assert_eq!(
            parse_list(out, dir),
            Listed {
                npm: true,
                dir: true
            }
        );
        let out = "User packages:\n  npm:@yusukeshib/pi-babysit-extra\n\nProject packages:\n  npm:@yusukeshib/pi-babysit\n  /home/u/.babysit/pi\n";
        assert_eq!(parse_list(out, dir), Listed::default());
        assert_eq!(
            parse_list("No packages installed.\n", dir),
            Listed::default()
        );
        let colored =
            "\u{1b}[1mUser packages:\u{1b}[22m\n  npm:@yusukeshib/pi-babysit (filtered)\n";
        assert!(parse_list(colored, dir).npm);
    }

    #[test]
    fn parse_list_resolves_a_missing_relative_source_against_the_agent_dir() {
        // pi lists a local source whose directory is gone without a resolved
        // path line.
        let dir = Path::new("/home/u/.babysit/pi");
        let out = "User packages:\n  ../../.babysit/pi\n";
        let agent = Path::new("/home/u/.pi/agent");
        assert!(parse_list_in(out, dir, Some(agent)).dir);
        assert!(!parse_list_in(out, dir, Some(Path::new("/other/.pi/agent"))).dir);
        assert!(!parse_list_in(out, dir, None).dir);
        assert_eq!(
            normalize_lexically(Path::new("/a/b/./../../c/d")),
            Path::new("/c/d")
        );
    }

    #[test]
    fn write_files_replaces_and_prunes_only_top_level_regular_files() {
        let dir = std::env::temp_dir().join(format!("babysit-pi-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("old.ts"), "x").unwrap();
        std::fs::write(dir.join("index.ts"), "stale").unwrap();
        std::fs::write(dir.join("sub/keep"), "x").unwrap();
        let report = write_files(&dir).unwrap();
        assert_eq!(report.removed, vec!["old.ts".to_string()]);
        assert_eq!(
            std::fs::read_to_string(dir.join("index.ts")).unwrap(),
            FILES[0].1
        );
        assert!(dir.join("sub/keep").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refresh_after_upgrade_only_runs_when_installed() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("babysit-pi-refresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let bs = Babysit::new(&root);
        let marker = root.join("ran");
        let exe = root.join("fake-babysit");
        std::fs::write(
            &exe,
            format!("#!/bin/sh\necho \"$@\" > '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(refresh_after_upgrade(&bs, &exe), Refresh::NotInstalled);
        assert!(
            !marker.exists(),
            "nothing runs without an installed extension"
        );

        std::fs::create_dir_all(bs.pi_dir()).unwrap();
        assert_eq!(refresh_after_upgrade(&bs, &exe), Refresh::Updated);
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().trim(),
            "pi install --files-only"
        );

        std::fs::write(&exe, "#!/bin/sh\necho boom >&2\nexit 3\n").unwrap();
        assert!(matches!(
            refresh_after_upgrade(&bs, &exe),
            Refresh::Failed(msg) if msg.contains("boom")
        ));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
