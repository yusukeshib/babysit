//! `babysit cat`: a file's bytes on stdout, so a client can download a file
//! from a host it reaches only through babysit (`--host`).
//!
//! Clients pass paths that agents wrote, such as a pi `read` call's path.
//! pi's `read` finds a file whose name differs slightly from what the model
//! typed (`resolveReadPath` in pi 1.9.0), so a path that pi read must not
//! fail here: a path that names no file is retried with the same variants.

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
    // A path that names no file: the first of pi's variants that does, else
    // the path given (so the error names it).
    let file = if file.exists() {
        file
    } else {
        pi_variants(path)
            .iter()
            .filter_map(|v| resolve(v, &base, home.as_deref()).ok())
            .find(|f| f.exists())
            .unwrap_or(file)
    };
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

/// Unicode spaces that pi reads as a plain space in a path
/// (`UNICODE_SPACES`).
fn is_unicode_space(c: char) -> bool {
    matches!(
        c,
        '\u{00A0}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}'
    )
}

/// The paths pi's `read` tries for `path` after `path` itself, in pi's
/// order (`resolveToCwd` and `resolveReadPath`): `path` with Unicode spaces
/// read as plain spaces and a leading `@` dropped, then that path with
/// - a narrow no-break space before `AM.` / `PM.` (macOS screenshot names),
/// - Unicode NFD (macOS file names),
/// - `’` for `'` (macOS screenshot names in some languages),
/// - NFD and `’` together.
fn pi_variants(path: &str) -> Vec<String> {
    use unicode_normalization::UnicodeNormalization as _;
    let spaces: String = path
        .chars()
        .map(|c| if is_unicode_space(c) { ' ' } else { c })
        .collect();
    let normalized = spaces.strip_prefix('@').unwrap_or(&spaces).to_owned();
    let screenshot = regex::Regex::new("(?i) (AM|PM)\\.")
        .expect("a valid pattern")
        .replace_all(&normalized, "\u{202F}$1.")
        .into_owned();
    let nfd: String = normalized.nfd().collect();
    let curly = normalized.replace('\'', "\u{2019}");
    let nfd_curly = nfd.replace('\'', "\u{2019}");
    vec![normalized, screenshot, nfd, curly, nfd_curly]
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
    fn pi_variants_follow_pi_read() {
        // A macOS screenshot: a narrow no-break space before PM.
        let v = pi_variants("/Users/u/Desktop/Screenshot 2026-12-13 at 7.36.35 PM.png");
        assert_eq!(
            v[1],
            "/Users/u/Desktop/Screenshot 2026-12-13 at 7.36.35\u{202F}PM.png"
        );
        // Unicode spaces read as plain ones, and a leading `@` goes.
        assert_eq!(pi_variants("@a\u{00A0}b\u{3000}c")[0], "a b c");
        // NFD, the curly apostrophe, and both.
        let v = pi_variants("Capture d'\u{00E9}cran.png");
        assert_eq!(v[2], "Capture d'e\u{0301}cran.png");
        assert_eq!(v[3], "Capture d\u{2019}\u{00E9}cran.png");
        assert_eq!(v[4], "Capture d\u{2019}e\u{0301}cran.png");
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
