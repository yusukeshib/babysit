//! `babysit cat`: a file's bytes on stdout, so a client can download a file
//! from a host it reaches only through babysit (`--host`).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::AsyncWriteExt as _;

use crate::paths::Babysit;
use crate::session;

/// Prints the file at `path` to stdout. A relative path starts at the
/// working directory of `session` when given, else at the current directory.
/// A given `session` must exist, whatever the path.
pub async fn cat(bs: &Babysit, session: Option<String>, path: &str) -> Result<()> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let id = match session {
        Some(s) => Some(session::resolve(bs, Some(s)).await?),
        None => None,
    };
    let base = match id {
        Some(id) if is_relative(path) => {
            let meta = session::read_meta(bs, &id).await?;
            Some(meta.cwd.ok_or_else(|| {
                anyhow!(
                    "session `{id}` has no recorded working directory (started before babysit \
                     0.26); give an absolute path"
                )
            })?)
        }
        _ => None,
    };
    let base = match base {
        Some(b) => b,
        None => std::env::current_dir().context("reading the current directory")?,
    };
    let file = resolve(path, &base, home.as_deref())?;
    let mut f = tokio::fs::File::open(&file)
        .await
        .with_context(|| format!("opening {}", file.display()))?;
    if f.metadata().await?.is_dir() {
        bail!("{} is a directory", file.display());
    }
    let mut out = tokio::io::stdout();
    tokio::io::copy(&mut f, &mut out)
        .await
        .with_context(|| format!("reading {}", file.display()))?;
    out.flush().await?;
    Ok(())
}

/// Whether `path` is relative after `~` expansion (`~` paths are not).
fn is_relative(path: &str) -> bool {
    !(path == "~" || path.starts_with("~/") || Path::new(path).is_absolute())
}

/// `path` with `~` expanded to `home` and a relative path joined to `base`.
fn resolve(path: &str, base: &Path, home: Option<&Path>) -> Result<PathBuf> {
    if path.is_empty() {
        bail!("no path given");
    }
    if path == "~" || path.starts_with("~/") {
        let home = home.ok_or_else(|| anyhow!("HOME is not set; cannot expand `~`"))?;
        return Ok(match path.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => home.to_path_buf(),
        });
    }
    Ok(base.join(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_home_absolute_and_relative_paths() {
        let base = Path::new("/work/repo");
        let home = Some(Path::new("/home/u"));
        assert_eq!(
            resolve("~/a.txt", base, home).unwrap(),
            Path::new("/home/u/a.txt")
        );
        assert_eq!(resolve("~", base, home).unwrap(), Path::new("/home/u"));
        assert_eq!(resolve("/etc/x", base, home).unwrap(), Path::new("/etc/x"));
        assert_eq!(
            resolve("src/main.rs", base, home).unwrap(),
            Path::new("/work/repo/src/main.rs")
        );
        // `~user` is not expanded: it is a relative name.
        assert_eq!(
            resolve("~other/x", base, home).unwrap(),
            Path::new("/work/repo/~other/x")
        );
        assert!(resolve("", base, home).is_err());
        assert!(resolve("~/x", base, None).is_err());
    }

    #[test]
    fn only_relative_paths_need_the_session() {
        assert!(is_relative("a/b"));
        assert!(is_relative("~other"));
        assert!(!is_relative("/a"));
        assert!(!is_relative("~"));
        assert!(!is_relative("~/a"));
    }
}
