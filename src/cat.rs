//! `babysit cat`: a file's bytes on stdout, so a client can download a file
//! from a host it reaches only through babysit (`--host`). `cat --offset`
//! resumes an interrupted download, and `babysit digest` (SHA-256 and size)
//! checks the result.
//!
//! One tailnet connection carries at most its TCP window per round trip
//! (64 KiB in tailscale-rs's netstack, which has no congestion control to
//! make a larger window safe), so `cat --host` fetches a large file in
//! blocks over several connections at once ([`cat_remote`]).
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

/// Prints the file at `path` to stdout, from byte `offset` on. A relative
/// path starts at the working directory of `session` when given, else at the
/// current directory. A given `session` must exist, whatever the path. With
/// `length`, at most that many bytes.
pub async fn cat(
    bs: &Babysit,
    session: Option<String>,
    offset: u64,
    length: Option<u64>,
    path: &str,
) -> Result<()> {
    use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
    let file = locate(bs, session, path).await?;
    let mut f = open_regular(&file).await?;
    if offset > 0 {
        let size = f.metadata().await?.len();
        if offset > size {
            bail!(
                "offset {offset} is past the end of {} ({size} bytes)",
                file.display()
            );
        }
        f.seek(std::io::SeekFrom::Start(offset))
            .await
            .with_context(|| format!("seeking in {}", file.display()))?;
    }
    let mut f = f.take(length.unwrap_or(u64::MAX));
    let mut out = tokio::io::stdout();
    tokio::io::copy(&mut f, &mut out)
        .await
        .with_context(|| format!("reading {}", file.display()))?;
    out.flush().await?;
    Ok(())
}

/// Prints the size in bytes of the file at `path`, found as [`cat`] finds
/// it (`cat --size`).
pub async fn size(bs: &Babysit, session: Option<String>, path: &str) -> Result<()> {
    let file = locate(bs, session, path).await?;
    let size = open_regular(&file).await?.metadata().await?.len();
    let mut out = tokio::io::stdout();
    out.write_all(format!("{size}\n").as_bytes()).await?;
    out.flush().await?;
    Ok(())
}

/// Bytes per block of a parallel `cat --host`.
const BLOCK: u64 = 8 << 20;

/// `cat --host` streams up to this many bytes over an ordinary connection;
/// more go in blocks, over bulk connections that wait for their turn.
const SMALL: u64 = 256 << 10;

/// Blocks of a parallel `cat --host` in flight at once (connections, and
/// at most this many blocks held in memory).
const PARALLEL: usize = 8;

/// `cat --host`: the file at `path` on `host`, from byte `offset` on, to
/// stdout. Returns the exit code, as a remote call does.
///
/// More than [`SMALL`] bytes are fetched as blocks of [`BLOCK`] bytes,
/// [`PARALLEL`] at a time, each over its own connection (`cat --offset
/// --length`), and printed in order; the download ends at the size the
/// file had at the start. After a failed block, what was printed is the
/// file's start, so `cat --offset` resumes it. A remote babysit without
/// `cat --size` (older than this one) streams the file over one connection.
///
/// The blocks are bulk connections, of which this machine opens only a few
/// at once for all its processes. A block is collected in memory, so a
/// reader that stops taking the output does not keep others from their turn;
/// the streamed cases write straight to stdout and so are never bulk.
pub async fn cat_remote(
    bs: &Babysit,
    host: &str,
    session: Option<String>,
    offset: u64,
    path: &str,
) -> Result<i32> {
    use crate::remote;
    let args = |extra: &[String]| {
        let mut args = vec!["cat".to_string()];
        if let Some(session) = &session {
            args.push(format!("--session={session}"));
        }
        args.extend_from_slice(extra);
        args.push("--".into());
        args.push(path.into());
        args
    };
    let stream = |offset: u64| {
        let args = args(&[format!("--offset={offset}")]);
        async move { remote::proxy(bs, host, &args).await }
    };
    let probe = remote::capture(bs, host, &args(&["--size".into()])).await?;
    let size = match probe.code {
        0 => String::from_utf8_lossy(&probe.stdout)
            .trim()
            .parse::<u64>()
            .ok(),
        // A usage error: an older babysit without `--size`.
        2 => None,
        code => {
            let mut err = tokio::io::stderr();
            err.write_all(&probe.stderr).await?;
            err.flush().await?;
            return Ok(code);
        }
    };
    let Some(size) = size else {
        return stream(offset).await;
    };
    // An offset past the end fails there, with the remote's message.
    if offset > size || size - offset <= SMALL {
        return stream(offset).await;
    }

    let mut blocks = (offset..size).step_by(BLOCK as usize).map(|start| {
        let length = BLOCK.min(size - start);
        let args = args(&[format!("--offset={start}"), format!("--length={length}")]);
        let (bs, host) = (bs.clone(), host.to_string());
        tokio::spawn(async move {
            let output = remote::capture_bulk(&bs, &host, &args).await;
            (length, output)
        })
    });
    let mut pending: std::collections::VecDeque<_> = blocks.by_ref().take(PARALLEL).collect();
    let mut out = tokio::io::stdout();
    while let Some(block) = pending.pop_front() {
        let (length, output) = block.await?;
        let output = output?;
        if output.code != 0 {
            out.flush().await?;
            let mut err = tokio::io::stderr();
            err.write_all(&output.stderr).await?;
            err.flush().await?;
            return Ok(output.code);
        }
        if output.stdout.len() as u64 != length {
            out.flush().await?;
            bail!("{path} on {host} changed during the download (it shrank)");
        }
        out.write_all(&output.stdout).await?;
        pending.extend(blocks.next());
    }
    out.flush().await?;
    Ok(0)
}

/// Prints the SHA-256 and size of the file at `path`, found as [`cat`]
/// finds it: `<hex>  <size>  <path>`, or a JSON object with `json`.
pub async fn digest(bs: &Babysit, session: Option<String>, json: bool, path: &str) -> Result<()> {
    let file = locate(bs, session, path).await?;
    let f = open_regular(&file).await?.into_std().await;
    let (sha256, size) = tokio::task::spawn_blocking(move || sha256_of(f))
        .await?
        .with_context(|| format!("reading {}", file.display()))?;
    let shown = file.display().to_string();
    let line = if json {
        serde_json::json!({ "path": shown, "size": size, "sha256": sha256 }).to_string()
    } else {
        format!("{sha256}  {size}  {shown}")
    };
    let mut out = tokio::io::stdout();
    out.write_all(format!("{line}\n").as_bytes()).await?;
    out.flush().await?;
    Ok(())
}

/// The lowercase hex SHA-256 of everything `reader` yields, and its length.
fn sha256_of(mut reader: impl std::io::Read) -> std::io::Result<(String, u64)> {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut size = 0u64;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    let hex = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok((hex, size))
}

/// The file that `path` names: `~` expanded, a relative path joined to the
/// working directory of `session` (else the current directory), and a path
/// that names no file retried as pi's `read` retries it.
async fn locate(bs: &Babysit, session: Option<String>, path: &str) -> Result<PathBuf> {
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
    Ok(file)
}

/// Opens `file` for reading if it is a regular file; a FIFO, socket or
/// device (which never ends, like `/dev/zero`, or waits for input, like a
/// tty) is refused. Its type is checked before the open, so such a file is
/// not even opened (opening a device can have effects of its own), and
/// again on the descriptor that was opened, so the file cannot be swapped
/// in between. The open does not wait either (`O_NONBLOCK`: a FIFO without
/// a writer would block it forever).
async fn open_regular(file: &Path) -> Result<tokio::fs::File> {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    use std::os::fd::AsRawFd;
    let named = tokio::fs::metadata(file)
        .await
        .with_context(|| format!("opening {}", file.display()))?;
    ensure_regular(file, named.file_type())?;
    let f = tokio::fs::OpenOptions::new()
        .read(true)
        .custom_flags(OFlag::O_NONBLOCK.bits())
        .open(file)
        .await
        .with_context(|| format!("opening {}", file.display()))?;
    ensure_regular(file, f.metadata().await?.file_type())?;
    // Reads of a regular file never wait anyway; clear the flag so nothing
    // downstream sees it.
    let flags = fcntl(f.as_raw_fd(), FcntlArg::F_GETFL)?;
    let flags = OFlag::from_bits_truncate(flags) - OFlag::O_NONBLOCK;
    fcntl(f.as_raw_fd(), FcntlArg::F_SETFL(flags))?;
    Ok(f)
}

fn ensure_regular(file: &Path, kind: std::fs::FileType) -> Result<()> {
    if kind.is_dir() {
        bail!("{} is a directory", file.display());
    }
    if !kind.is_file() {
        bail!("{} is not a regular file", file.display());
    }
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

    /// A FIFO without a writer is refused at once instead of blocking the
    /// open, and a device is refused too.
    #[tokio::test]
    async fn only_regular_files_are_opened() {
        let dir = std::env::temp_dir().join(format!(
            "babysit-cat-{}-{}",
            std::process::id(),
            session::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("fifo");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let file = dir.join("file");
        std::fs::write(&file, b"bytes").unwrap();
        let opened = tokio::time::timeout(std::time::Duration::from_secs(5), open_regular(&fifo))
            .await
            .expect("opening a FIFO blocked");
        let error = opened.expect_err("a FIFO was opened");
        assert!(
            error.to_string().contains("not a regular file"),
            "{error:#}"
        );
        let error = open_regular(Path::new("/dev/zero")).await.err().unwrap();
        assert!(
            error.to_string().contains("not a regular file"),
            "{error:#}"
        );
        let error = open_regular(&dir).await.err().unwrap();
        assert!(error.to_string().contains("is a directory"), "{error:#}");
        let mut opened = open_regular(&file).await.unwrap();
        let mut bytes = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut opened, &mut bytes)
            .await
            .unwrap();
        assert_eq!(bytes, b"bytes");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sha256_of_matches_known_digests() {
        assert_eq!(
            sha256_of(&b""[..]).unwrap(),
            (
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string(),
                0
            )
        );
        // Longer than one read buffer, so the digest spans several updates.
        let big = vec![b'a'; (1 << 20) + 3];
        let (_, size) = sha256_of(&big[..]).unwrap();
        assert_eq!(size, (1 << 20) + 3);
        assert_eq!(
            sha256_of(&b"abc"[..]).unwrap().0,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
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
