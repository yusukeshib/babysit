//! The running babysit executable on disk, and whether it was replaced
//! (upgraded) since this process started.

use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// A path to the running babysit that survives upgrades: argv[0] resolved
/// through `PATH` without following symlinks (a Homebrew symlink keeps
/// pointing at the current version), else `current_exe()`.
pub fn stable_exe() -> PathBuf {
    let argv0 = std::env::args_os().next();
    argv0
        .and_then(|argv0| resolve_argv0(&argv0, std::env::var_os("PATH")))
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| PathBuf::from("babysit"))
}

fn resolve_argv0(argv0: &OsString, path: Option<OsString>) -> Option<PathBuf> {
    let candidate = Path::new(argv0);
    if candidate.components().count() > 1 {
        let absolute = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            std::env::current_dir().ok()?.join(candidate)
        };
        return absolute.is_file().then_some(absolute);
    }
    // As `execvp` does: the first regular file with an execute bit.
    std::env::split_paths(&path?)
        .map(|dir| dir.join(candidate))
        .find(|full| full.is_absolute() && is_executable_file(full))
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// What the executable path pointed at: its resolved target and file
/// identity. A Homebrew upgrade repoints the symlink (new target); an
/// in-place replacement (`babysit upgrade`) gives a new inode or mtime.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Identity {
    target: PathBuf,
    dev: u64,
    ino: u64,
    modified: Option<SystemTime>,
}

fn identity(path: &Path) -> Option<Identity> {
    let target = std::fs::canonicalize(path).ok()?;
    let meta = std::fs::metadata(&target).ok()?;
    Some(Identity {
        target,
        dev: meta.dev(),
        ino: meta.ino(),
        modified: meta.modified().ok(),
    })
}

/// Notices when the babysit executable this process was started as has been
/// replaced on disk, so a long-running command (such as `events`) can end
/// and let its client reconnect to the new version.
pub struct ExeWatch {
    path: PathBuf,
    initial: Option<Identity>,
}

impl ExeWatch {
    /// Watches [`stable_exe`].
    pub fn new() -> Self {
        Self::at(stable_exe())
    }

    pub fn at(path: PathBuf) -> Self {
        let initial = identity(&path);
        Self { path, initial }
    }

    /// True once the path resolves to a different file than at start. A
    /// path that is missing right now (mid-upgrade) is not a replacement
    /// yet.
    pub fn replaced(&self) -> bool {
        match (&self.initial, identity(&self.path)) {
            (Some(initial), Some(now)) => *initial != now,
            _ => false,
        }
    }
}

impl Default for ExeWatch {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "babysit-exe-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_repointed_symlink_is_a_replacement() {
        let dir = scratch("link");
        std::fs::write(dir.join("v1"), "one").unwrap();
        std::fs::write(dir.join("v2"), "two").unwrap();
        let link = dir.join("babysit");
        std::os::unix::fs::symlink(dir.join("v1"), &link).unwrap();
        let watch = ExeWatch::at(link.clone());
        assert!(!watch.replaced());
        std::fs::remove_file(&link).unwrap();
        // Mid-upgrade: missing is not a replacement yet.
        assert!(!watch.replaced());
        std::os::unix::fs::symlink(dir.join("v2"), &link).unwrap();
        assert!(watch.replaced());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_replaced_in_place_is_a_replacement() {
        let dir = scratch("file");
        let exe = dir.join("babysit");
        std::fs::write(&exe, "old").unwrap();
        let watch = ExeWatch::at(exe.clone());
        assert!(!watch.replaced());
        // `self_update` writes a new file and renames it over the old one.
        std::fs::write(dir.join("new"), "new").unwrap();
        std::fs::rename(dir.join("new"), &exe).unwrap();
        assert!(watch.replaced());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn argv0_resolves_through_path_without_canonicalizing() {
        let dir = std::env::temp_dir().join(format!("babysit-argv0-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("babysit-fake");
        std::fs::write(&exe, "").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let resolved = resolve_argv0(&"babysit-fake".into(), Some(dir.clone().into_os_string()));
        assert_eq!(resolved, Some(exe.clone()));
        assert_eq!(
            resolve_argv0(&exe.clone().into_os_string(), None),
            Some(exe)
        );
        assert_eq!(
            resolve_argv0(&"missing".into(), Some(dir.into_os_string())),
            None
        );
    }

    /// Like `execvp`, the `PATH` search skips a file that is not executable
    /// and a directory of the same name.
    #[test]
    fn argv0_path_search_skips_non_executable_entries() {
        let dir = scratch("path-order");
        let (first, second, third) = (dir.join("a"), dir.join("b"), dir.join("c"));
        for d in [&first, &second, &third] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(first.join("babysit-fake"), "").unwrap();
        std::fs::create_dir_all(second.join("babysit-fake")).unwrap();
        let exe = third.join("babysit-fake");
        std::fs::write(&exe, "").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths([&first, &second, &third]).unwrap();
        assert_eq!(resolve_argv0(&"babysit-fake".into(), Some(path)), Some(exe));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
