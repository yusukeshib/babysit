//! `babysit put`: stdin's bytes into a file for a session, so a client can
//! upload a file to a host it reaches only through babysit (`--host`).
//!
//! The file lands in `<root>/uploads/<session id>/<NAME>` (`~/.babysit/...`
//! for the CLI). An existing name is never overwritten: the new file gets the
//! next free "name 2.ext" style name, as the Finder does.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tokio::io::AsyncWriteExt as _;

use crate::paths::Babysit;
use crate::session;

/// Writes stdin to a new file named after `name` in `session`'s uploads
/// directory and prints the absolute path written as one line.
pub async fn put(bs: &Babysit, session: &str, name: &str) -> Result<()> {
    validate_name(name)?;
    let id = session::resolve(bs, Some(session.to_string())).await?;
    let dir = bs.uploads_dir(&id);
    let path = write_new(&dir, name, &mut tokio::io::stdin()).await?;
    let mut out = tokio::io::stdout();
    out.write_all(format!("{}\n", path.display()).as_bytes())
        .await?;
    out.flush().await?;
    Ok(())
}

/// A plain file name: not empty, no `/`, not `.` or `..`, no NUL.
fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("no file name given");
    }
    if name.contains('/') || name.contains('\0') || name == "." || name == ".." {
        bail!("`{name}` is not a plain file name");
    }
    Ok(())
}

/// Copies `input` into a hidden temp file in `dir` (created if missing), then
/// links it to the first free name from [`candidates`]. Linking fails rather
/// than replaces when the name exists, so a concurrent upload of the same
/// name cannot be clobbered. Returns the path written.
async fn write_new(
    dir: &Path,
    name: &str,
    input: &mut (impl tokio::io::AsyncRead + Unpin),
) -> Result<PathBuf> {
    tokio::fs::create_dir_all(dir)
        .await
        .with_context(|| format!("creating {}", dir.display()))?;
    // A fixed-length name: one built from `name` could exceed NAME_MAX even
    // when `name` itself fits.
    let temp = dir.join(format!(
        ".put.{}.{}.part",
        std::process::id(),
        session::new_id()
    ));
    let result = async {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .await
            .with_context(|| format!("creating {}", temp.display()))?;
        tokio::io::copy(input, &mut file)
            .await
            .context("reading stdin")?;
        file.flush().await?;
        file.sync_all().await?;
        drop(file);
        for candidate in candidates(name) {
            let path = dir.join(&candidate);
            match tokio::fs::hard_link(&temp, &path).await {
                Ok(()) => return Ok(path),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(e).with_context(|| format!("writing {}", path.display()));
                }
            }
        }
        unreachable!("candidates never ends")
    }
    .await;
    let _ = tokio::fs::remove_file(&temp).await;
    result
}

/// `name`, then "name 2.ext", "name 3.ext", … The extension is the part
/// after the last dot; a leading dot (`.env`) does not start one.
fn candidates(name: &str) -> impl Iterator<Item = String> + '_ {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    std::iter::once(name.to_string()).chain((2u64..).map(move |n| format!("{stem} {n}{ext}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_names_like_the_finder() {
        let first = |name: &str| candidates(name).take(3).collect::<Vec<_>>();
        assert_eq!(first("a.txt"), ["a.txt", "a 2.txt", "a 3.txt"]);
        assert_eq!(first("Makefile"), ["Makefile", "Makefile 2", "Makefile 3"]);
        assert_eq!(first(".env"), [".env", ".env 2", ".env 3"]);
        assert_eq!(first("x.tar.gz"), ["x.tar.gz", "x.tar 2.gz", "x.tar 3.gz"]);
    }

    /// A name near NAME_MAX (255 bytes) is stored: the temp file's name does
    /// not grow with it.
    #[tokio::test]
    async fn stores_a_name_of_maximal_length() {
        let dir = std::env::temp_dir().join(format!(
            "babysit-put-long-{}-{}",
            std::process::id(),
            session::new_id()
        ));
        let name = format!("{}.txt", "n".repeat(250));
        let path = write_new(&dir, &name, &mut &b"data"[..]).await;
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .map(|d| d.flatten().map(|e| e.file_name()).collect())
            .unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        let path = path.unwrap();
        assert_eq!(path, dir.join(&name));
        assert_eq!(entries, [std::ffi::OsString::from(&name)]);
    }

    #[test]
    fn accepts_only_plain_file_names() {
        assert!(validate_name("a.txt").is_ok());
        assert!(validate_name(".env").is_ok());
        assert!(validate_name("a..b").is_ok());
        assert!(validate_name("").is_err());
        assert!(validate_name(".").is_err());
        assert!(validate_name("..").is_err());
        assert!(validate_name("a/b").is_err());
        assert!(validate_name("/etc/passwd").is_err());
        assert!(validate_name("../x").is_err());
    }
}
