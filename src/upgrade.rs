//! `babysit upgrade`: replace this binary with the newest published release.
//!
//! The release must be newer than this binary (never a downgrade, never a
//! prerelease), its download must match the published `.sha256`, and the
//! downloaded binary must report the expected version before it replaces the
//! running one. Installs managed by a package manager are left to it.

use crate::Babysit;
use crate::plugin::{Refresh, refresh_after_upgrade, refresh_command};
use anyhow::{Context, Result, anyhow, bail};
use semver::Version;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const REPO: &str = "yusukeshib/babysit";

pub fn run(bs: &Babysit) -> Result<i32> {
    let current: Version = env!("CARGO_PKG_VERSION").parse()?;
    println!("Current version: {current}");

    // Resolve before replacing: on Linux the old path reads as `(deleted)`
    // afterwards.
    let exe = std::env::current_exe()?;
    let installed = exe.canonicalize().unwrap_or_else(|_| exe.clone());
    if let Some(manager) = package_manager(&installed) {
        bail!(
            "{} is managed by {}; upgrade it with {} instead",
            installed.display(),
            manager.name,
            manager.upgrade
        );
    }

    println!("Checking for updates...");
    let releases = parse_releases(&fetch(&format!(
        "https://api.github.com/repos/{REPO}/releases?per_page=100"
    ))?)?;
    let latest = newest_release(&releases).ok_or_else(|| anyhow!("No releases found"))?;
    println!("Latest version: {}", latest.version);
    if latest.version <= current {
        println!("Already at the latest version.");
        return Ok(0);
    }

    let asset = asset_name()?;
    println!("Looking for asset: {asset}");
    let checksum_asset = format!("{asset}.sha256");
    for name in [&asset, &checksum_asset] {
        if !latest.assets.iter().any(|a| a == name) {
            bail!(
                "Asset '{name}' not found for this platform. Available assets: {}",
                latest.assets.join(", ")
            );
        }
    }
    let base = format!("https://github.com/{REPO}/releases/download/{}", latest.tag);

    println!("Downloading new version...");
    let dir = installed
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", installed.display()))?;
    let mut temp = TempFile::create_in(dir)?;
    self_update::Download::from_url(&format!("{base}/{asset}"))
        .download_to(temp.file())
        .map_err(|e| anyhow!("Download failed: {e}"))?;
    let expected = parse_sha256(&String::from_utf8_lossy(&fetch(&format!(
        "{base}/{checksum_asset}"
    ))?))?;
    let path = temp.finish()?;
    let actual = sha256_file(&path)?;
    if actual != expected {
        bail!(
            "Checksum mismatch for {asset}: expected {expected}, got {actual}; nothing was installed"
        );
    }
    check_version(&run_version(&path)?, &latest.version)?;

    println!("Installing update...");
    self_update::self_replace::self_replace(&path)
        .map_err(|e| anyhow!("Failed to replace {}: {e}", installed.display()))?;

    println!("Upgraded from {current} to {}.", latest.version);
    // The extension must match the new binary; let the new binary write it.
    for (integration, refresh) in refresh_after_upgrade(bs, &exe) {
        match refresh {
            Refresh::NotInstalled => {}
            Refresh::Updated => println!(
                "Updated {} to {}; {}.",
                integration.label(),
                latest.version,
                match integration {
                    crate::plugin::Integration::Pi => "run /reload in running pi sessions",
                    crate::plugin::Integration::Claude => "restart running Claude Code sessions",
                }
            ),
            Refresh::Failed(err) => eprintln!(
                "warning: could not update {} ({err}); run `{}`",
                integration.label(),
                refresh_command(integration)
            ),
        }
    }
    Ok(0)
}

/// A package manager that owns an installed binary.
#[derive(Debug, PartialEq, Eq)]
struct PackageManager {
    name: &'static str,
    upgrade: &'static str,
}

/// The package manager that installed the binary at `path` (resolved), if
/// any: replacing its file would bypass (or, in the Nix store, corrupt) it.
fn package_manager(path: &Path) -> Option<PackageManager> {
    if path.starts_with("/nix/store") {
        return Some(PackageManager {
            name: "Nix",
            upgrade: "Nix (e.g. `nix profile upgrade`)",
        });
    }
    if path.components().any(|c| c.as_os_str() == "Cellar") {
        return Some(PackageManager {
            name: "Homebrew",
            upgrade: "`brew upgrade babysit`",
        });
    }
    None
}

/// One published release.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Release {
    tag: String,
    version: Version,
    assets: Vec<String>,
}

/// The stable releases in a GitHub `GET /repos/…/releases` response: drafts,
/// prereleases (flagged, or with a semver prerelease part) and tags that are
/// not `v<semver>` are left out.
fn parse_releases(body: &[u8]) -> Result<Vec<Release>> {
    let value: serde_json::Value =
        serde_json::from_slice(body).context("parsing the release list")?;
    let list = value
        .as_array()
        .ok_or_else(|| anyhow!("unexpected release list: {value}"))?;
    Ok(list
        .iter()
        .filter(|r| !r["draft"].as_bool().unwrap_or(false))
        .filter(|r| !r["prerelease"].as_bool().unwrap_or(false))
        .filter_map(|r| {
            let tag = r["tag_name"].as_str()?;
            let version = Version::parse(tag.strip_prefix('v').unwrap_or(tag)).ok()?;
            if !version.pre.is_empty() {
                return None;
            }
            let assets = r["assets"]
                .as_array()
                .map(|assets| {
                    assets
                        .iter()
                        .filter_map(|a| a["name"].as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            Some(Release {
                tag: tag.to_string(),
                version,
                assets,
            })
        })
        .collect())
}

/// The release with the highest version (the list is ordered by creation,
/// which a patch release on an older line breaks).
fn newest_release(releases: &[Release]) -> Option<&Release> {
    releases.iter().max_by(|a, b| a.version.cmp(&b.version))
}

/// The SHA-256 digest in a `sha256sum`/`shasum -a 256` line, lowercase.
fn parse_sha256(text: &str) -> Result<String> {
    let digest = text.split_whitespace().next().unwrap_or("");
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid checksum file: {:?}", text.trim());
    }
    Ok(digest.to_ascii_lowercase())
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        context.update(&buffer[..read]);
    }
    Ok(context
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Run `<path> --version` (bounded in time) and return its stdout.
fn run_version(path: &Path) -> Result<String> {
    let mut child = std::process::Command::new(path)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("the downloaded binary does not run ({})", path.display()))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("the downloaded binary did not answer --version");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut stdout = String::new();
    if let Some(mut out) = child.stdout.take() {
        out.read_to_string(&mut stdout)?;
    }
    if !status.success() {
        bail!("the downloaded binary failed to run --version ({status})");
    }
    Ok(stdout)
}

/// The output of `babysit --version` must name `expected`.
fn check_version(output: &str, expected: &Version) -> Result<()> {
    if output.trim() != format!("babysit {expected}") {
        bail!(
            "the downloaded binary reports {:?}, expected babysit {expected}; nothing was installed",
            output.trim()
        );
    }
    Ok(())
}

/// Fetch `url` into memory.
fn fetch(url: &str) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    self_update::Download::from_url(url)
        .download_to(&mut body)
        .map_err(|e| anyhow!("Failed to fetch {url}: {e}"))?;
    Ok(body)
}

/// A new file with an unpredictable name in a directory, removed on drop
/// (from the moment it exists, so a failed download leaves nothing behind).
struct TempFile {
    path: PathBuf,
    file: Option<File>,
}

impl TempFile {
    /// Create the file exclusively (`O_CREAT | O_EXCL`: never through an
    /// existing file or symlink), readable only by the owner until
    /// [`finish`](Self::finish).
    fn create_in(dir: &Path) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        for _ in 0..16 {
            let path = dir.join(format!(".babysit-upgrade-{}", crate::session::new_id()));
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(file) => {
                    return Ok(Self {
                        path,
                        file: Some(file),
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!(
                            "cannot write the new binary next to the installed one in {}",
                            dir.display()
                        )
                    });
                }
            }
        }
        bail!("cannot create a temporary file in {}", dir.display())
    }

    fn file(&mut self) -> &mut File {
        self.file.as_mut().expect("the file is open until finish")
    }

    /// Flush and close the file and make it executable; returns its path.
    fn finish(&mut self) -> Result<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        if let Some(mut file) = self.file.take() {
            file.flush()?;
            file.sync_all()?;
            // Through the handle: never follows a path that changed meanwhile.
            file.set_permissions(fs::Permissions::from_mode(0o755))?;
        }
        Ok(self.path.clone())
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        drop(self.file.take());
        let _ = fs::remove_file(&self.path);
    }
}

fn asset_name() -> Result<String> {
    let arch = std::env::consts::ARCH;
    let os_name = match std::env::consts::OS {
        "macos" => "darwin",
        "linux" => "linux",
        other => bail!("Unsupported platform: {}", other),
    };
    Ok(format!("babysit-{}-{}", arch, os_name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "babysit-upgrade-{label}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A release list as GitHub returns it: newest created first.
    const RELEASES: &str = r#"[
        {"tag_name": "v0.31.0", "draft": true, "prerelease": false, "assets": []},
        {"tag_name": "v0.30.0-rc.1", "draft": false, "prerelease": true,
         "assets": [{"name": "babysit-aarch64-darwin"}]},
        {"tag_name": "v0.31.0-beta.1", "draft": false, "prerelease": false, "assets": []},
        {"tag_name": "v0.28.3", "draft": false, "prerelease": false,
         "assets": [{"name": "babysit-aarch64-darwin"}]},
        {"tag_name": "nightly", "draft": false, "prerelease": false, "assets": []},
        {"tag_name": "v0.29.0", "draft": false, "prerelease": false,
         "assets": [{"name": "babysit-aarch64-darwin"}, {"name": "babysit-aarch64-darwin.sha256"}]},
        {"tag_name": "v0.28.0", "draft": false, "prerelease": false, "assets": []}
    ]"#;

    #[test]
    fn picks_the_highest_stable_release() {
        let releases = parse_releases(RELEASES.as_bytes()).unwrap();
        let tags: Vec<&str> = releases.iter().map(|r| r.tag.as_str()).collect();
        assert_eq!(tags, ["v0.28.3", "v0.29.0", "v0.28.0"]);
        let newest = newest_release(&releases).unwrap();
        assert_eq!(newest.version, Version::new(0, 29, 0));
        assert_eq!(
            newest.assets,
            ["babysit-aarch64-darwin", "babysit-aarch64-darwin.sha256"]
        );
        assert!(newest_release(&[]).is_none());
        assert!(parse_releases(b"{\"message\": \"rate limited\"}").is_err());
    }

    #[test]
    fn only_a_strictly_newer_release_is_an_upgrade() {
        let releases = parse_releases(RELEASES.as_bytes()).unwrap();
        let newest = &newest_release(&releases).unwrap().version;
        let upgrades = |current: &str| newest > &Version::parse(current).unwrap();
        assert!(upgrades("0.28.3"));
        assert!(!upgrades("0.29.0"));
        // A build ahead of the last release is never downgraded.
        assert!(!upgrades("0.30.0"));
        assert!(!upgrades("0.30.0-dev"));
    }

    #[test]
    fn checksums_are_parsed_and_compared() {
        let dir = temp_dir("sha");
        let file = dir.join("bin");
        fs::write(&file, b"hello\n").unwrap();
        let digest = "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03";
        assert_eq!(sha256_file(&file).unwrap(), digest);
        assert_eq!(
            parse_sha256(&format!(
                "{}  babysit-aarch64-darwin\n",
                digest.to_uppercase()
            ))
            .unwrap(),
            digest
        );
        assert!(parse_sha256("<html>not found</html>").is_err());
        assert!(parse_sha256("").is_err());
        assert!(parse_sha256(&digest[1..]).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_new_binary_must_report_the_expected_version() {
        let expected = Version::new(0, 30, 0);
        assert!(check_version("babysit 0.30.0\n", &expected).is_ok());
        assert!(check_version("babysit 0.29.0\n", &expected).is_err());
        assert!(check_version("<!DOCTYPE html>", &expected).is_err());

        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("version");
        let good = dir.join("good");
        fs::write(&good, "#!/bin/sh\necho \"babysit 0.30.0\"\n").unwrap();
        fs::set_permissions(&good, fs::Permissions::from_mode(0o755)).unwrap();
        check_version(&run_version(&good).unwrap(), &expected).unwrap();
        // A proxy's HTML page saved as the binary does not run.
        let html = dir.join("html");
        fs::write(&html, "<html>captive portal</html>\n").unwrap();
        fs::set_permissions(&html, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            run_version(&html)
                .and_then(|out| check_version(&out, &expected))
                .is_err()
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn package_manager_installs_are_detected() {
        let manager = |p: &str| package_manager(Path::new(p)).map(|m| m.name);
        assert_eq!(
            manager("/nix/store/abc123-babysit-0.29.0/bin/babysit"),
            Some("Nix")
        );
        assert_eq!(
            manager("/opt/homebrew/Cellar/babysit/0.29.0/bin/babysit"),
            Some("Homebrew")
        );
        assert_eq!(
            manager("/home/linuxbrew/.linuxbrew/Cellar/babysit/0.29.0/bin/babysit"),
            Some("Homebrew")
        );
        assert_eq!(manager("/usr/local/bin/babysit"), None);
        assert_eq!(manager("/home/u/.cargo/bin/babysit"), None);
        assert_eq!(manager("/home/u/nix/store/babysit"), None);
    }

    #[test]
    fn temp_file_is_exclusive_private_and_removed_on_drop() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("temp");
        let path = {
            let mut temp = TempFile::create_in(&dir).unwrap();
            let path = temp.path.clone();
            assert!(
                path.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with(".babysit-upgrade-")
            );
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            temp.file().write_all(b"partial").unwrap();
            // Dropped as after a failed download: nothing is left.
            path
        };
        assert!(!path.exists());

        let mut temp = TempFile::create_in(&dir).unwrap();
        temp.file().write_all(b"bin").unwrap();
        let path = temp.finish().unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(fs::read(&path).unwrap(), b"bin");
        drop(temp);
        assert!(!path.exists());

        let missing = dir.join("missing");
        let error = TempFile::create_in(&missing).err().unwrap();
        assert!(format!("{error:#}").contains(&missing.display().to_string()));
        assert!(!format!("{error:#}").contains("sudo"));
        fs::remove_dir_all(&dir).unwrap();
    }
}
