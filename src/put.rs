//! `babysit put`: stdin's bytes into a file for a session, so a client can
//! upload a file to a host it reaches only through babysit (`--host`).
//!
//! The file lands in `<root>/uploads/<session id>/<NAME>` (`~/.babysit/...`
//! for the CLI). An existing name is never overwritten: the new file gets the
//! next free "name 2.ext" style name, as the Finder does.
//!
//! The bytes go to a hidden `.put.<pid>.<random>.part` file first, which
//! becomes the file only once stdin has ended cleanly and the data is synced.
//! A `put` that fails, or that is interrupted (SIGHUP, which a remote `put`
//! gets when its client goes away, SIGINT or SIGTERM) before it links the
//! file into place, removes it; one that was killed outright leaves it
//! behind, and the next `put` for the session removes it once its pid is
//! gone.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tokio::io::AsyncWriteExt as _;

use crate::paths::Babysit;
use crate::session;

/// The longest file name most file systems take (`NAME_MAX`), in bytes.
const NAME_MAX: usize = 255;

/// Writes stdin to a new file named after `name` in the uploads directory of
/// session `id` (already resolved) and prints the absolute path written as
/// one line.
pub async fn put(bs: &Babysit, id: &str, name: &str) -> Result<()> {
    validate_name(name)?;
    let dir = bs.uploads_dir(id);
    let interruption = interruption().context("installing signal handlers")?;
    let path = match write_new(&dir, name, &mut tokio::io::stdin(), interruption).await {
        Ok(path) => path,
        Err(error) => match error.downcast_ref::<Interrupted>() {
            // Exit at once: the blocking read of stdin cannot be cancelled,
            // and would hold up the runtime's shutdown.
            Some(interrupted) => {
                eprintln!("babysit: {error:#}");
                std::process::exit(128 + interrupted.signal);
            }
            None => return Err(error),
        },
    };
    let mut out = tokio::io::stdout();
    out.write_all(format!("{}\n", path.display()).as_bytes())
        .await?;
    out.flush().await?;
    Ok(())
}

/// A plain file name: not empty, no `/`, not `.` or `..`, no NUL or other
/// control character (the path is printed as one line).
fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("no file name given");
    }
    if name.contains('/') || name == "." || name == ".." {
        bail!("`{name}` is not a plain file name");
    }
    if name.chars().any(char::is_control) {
        bail!("{name:?} is not a plain file name: it contains a control character");
    }
    Ok(())
}

/// `put` stopped by a signal before the upload was stored.
#[derive(Debug)]
struct Interrupted {
    signal: i32,
}

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = nix::sys::signal::Signal::try_from(self.signal)
            .map(|signal| signal.as_str())
            .unwrap_or("a signal");
        write!(f, "interrupted by {name}; nothing was stored")
    }
}

impl std::error::Error for Interrupted {}

/// Resolves with the number of the first SIGHUP, SIGINT or SIGTERM.
fn interruption() -> std::io::Result<impl std::future::Future<Output = i32>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut hangup = signal(SignalKind::hangup())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = hangup.recv() => nix::libc::SIGHUP,
            _ = interrupt.recv() => nix::libc::SIGINT,
            _ = terminate.recv() => nix::libc::SIGTERM,
        }
    })
}

/// Copies `input` into a hidden temp file in `dir` (created if missing), then
/// links it to the first free name from [`candidates`]. Linking fails rather
/// than replaces when the name exists, so a concurrent upload of the same
/// name cannot be clobbered. Returns the path written. The temp file is
/// removed whatever happens, also when `interrupted` resolves (with a
/// signal number) before linking starts; that ends the upload with an
/// [`Interrupted`] error. From the first link on, the upload is no longer
/// stopped: a link cannot be cancelled once it runs.
async fn write_new(
    dir: &Path,
    name: &str,
    input: &mut (impl tokio::io::AsyncRead + Unpin),
    interrupted: impl std::future::Future<Output = i32>,
) -> Result<PathBuf> {
    tokio::fs::create_dir_all(dir)
        .await
        .with_context(|| format!("creating {}", dir.display()))?;
    sweep_stale_parts(dir).await;
    // A fixed-length name: one built from `name` could exceed NAME_MAX even
    // when `name` itself fits.
    let temp = dir.join(format!(
        ".put.{}.{}.part",
        std::process::id(),
        session::new_id()
    ));
    let mut interrupted = std::pin::pin!(interrupted);
    let result = async {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .await
            .with_context(|| format!("creating {}", temp.display()))?;
        tokio::select! {
            copied = tokio::io::copy(input, &mut file) => {
                copied.context("reading stdin")?;
            }
            signal = &mut interrupted => return Err(Interrupted { signal }.into()),
        }
        store(file, &temp, dir, name, interrupted.as_mut()).await
    }
    .await;
    let _ = tokio::fs::remove_file(&temp).await;
    result
}

/// Syncs `file`, the temp file at `temp` that holds all of the upload, and
/// links it to the first free name in `dir` (see [`write_new`]), unless
/// `interrupted` resolves first. That is watched through the flush and the
/// `sync_all`, which can take seconds for a large file, and checked once
/// more right before the first link. Leaves `temp` in place.
async fn store(
    mut file: tokio::fs::File,
    temp: &Path,
    dir: &Path,
    name: &str,
    mut interrupted: std::pin::Pin<&mut impl std::future::Future<Output = i32>>,
) -> Result<PathBuf> {
    tokio::select! {
        synced = async {
            file.flush().await?;
            file.sync_all().await
        } => synced.with_context(|| format!("writing {}", temp.display()))?,
        signal = &mut interrupted => return Err(Interrupted { signal }.into()),
    }
    drop(file);
    // A signal that came in during the last step.
    tokio::select! {
        biased;
        signal = &mut interrupted => return Err(Interrupted { signal }.into()),
        () = std::future::ready(()) => {}
    }
    for candidate in candidates(name) {
        let path = dir.join(&candidate);
        match tokio::fs::hard_link(temp, &path).await {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("writing {}", path.display()));
            }
        }
    }
    unreachable!("candidates never ends")
}

/// Removes the temp files of `put`s in `dir` whose process is gone (killed
/// before it could remove its own).
async fn sweep_stale_parts(dir: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(part_owner) else {
            continue;
        };
        if pid != std::process::id() && !session::is_pid_alive(pid) {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

/// The pid in a temp file name `.put.<pid>.<random>.part`.
fn part_owner(name: &str) -> Option<u32> {
    let rest = name.strip_prefix(".put.")?.strip_suffix(".part")?;
    let (pid, random) = rest.split_once('.')?;
    if random.is_empty() {
        return None;
    }
    pid.parse().ok()
}

/// `name`, then "name 2.ext", "name 3.ext", … The extension is the part
/// after the last dot; a leading dot (`.env`) does not start one. A numbered
/// name that would be longer than [`NAME_MAX`] bytes has its stem shortened
/// (or, when the extension alone is too long, the whole name).
fn candidates(name: &str) -> impl Iterator<Item = String> + '_ {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    std::iter::once(name.to_string()).chain((2u64..).map(move |n| {
        let suffix = format!(" {n}{ext}");
        // No room even for the stem's first character: shorten the whole
        // name instead, rather than drop the stem.
        let stem = NAME_MAX
            .checked_sub(suffix.len())
            .map(|room| prefix(stem, room))
            .filter(|stem| !stem.is_empty());
        match stem {
            Some(stem) => format!("{stem}{suffix}"),
            None => {
                let suffix = format!(" {n}");
                format!("{}{suffix}", prefix(name, NAME_MAX - suffix.len()))
            }
        }
    }))
}

/// The longest prefix of `text` of at most `max` bytes that ends on a
/// character boundary.
fn prefix(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "babysit-put-{label}-{}-{}",
            std::process::id(),
            session::new_id()
        ))
    }

    fn entries(dir: &Path) -> Vec<std::ffi::OsString> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .map(|d| d.flatten().map(|e| e.file_name()).collect())
            .unwrap_or_default();
        names.sort();
        names
    }

    fn never() -> std::future::Pending<i32> {
        std::future::pending()
    }

    #[test]
    fn numbers_names_like_the_finder() {
        let first = |name: &str| candidates(name).take(3).collect::<Vec<_>>();
        assert_eq!(first("a.txt"), ["a.txt", "a 2.txt", "a 3.txt"]);
        assert_eq!(first("Makefile"), ["Makefile", "Makefile 2", "Makefile 3"]);
        assert_eq!(first(".env"), [".env", ".env 2", ".env 3"]);
        assert_eq!(first("x.tar.gz"), ["x.tar.gz", "x.tar 2.gz", "x.tar 3.gz"]);
    }

    /// Numbered names stay within NAME_MAX, cut on a character boundary.
    #[test]
    fn numbered_names_fit_name_max() {
        let long = format!("{}n.txt", "é".repeat(125));
        assert_eq!(long.len(), NAME_MAX);
        let numbered: Vec<_> = candidates(&long).skip(1).take(10).collect();
        for name in &numbered {
            assert!(name.len() <= NAME_MAX, "{} bytes", name.len());
            assert!(name.ends_with(".txt"), "{name}");
        }
        // 249 bytes of room would split an `é`.
        assert_eq!(numbered[0], format!("{} 2.txt", "é".repeat(124)));
        // An extension too long to keep: the whole name is shortened.
        let ext = format!("a.{}", "x".repeat(253));
        let second = candidates(&ext).nth(1).unwrap();
        assert!(
            second.len() <= NAME_MAX && second.ends_with(" 2"),
            "{second}"
        );
        // Room for one byte of the stem, whose first character takes two:
        // the whole name is shortened, not the stem dropped.
        let wide = format!("é.{}", "x".repeat(251));
        let second = candidates(&wide).nth(1).unwrap();
        assert_eq!(second, format!("{} 2", prefix(&wide, NAME_MAX - 2)));
        assert!(second.starts_with('é'), "{second}");
    }

    /// A name near NAME_MAX (255 bytes) is stored: the temp file's name does
    /// not grow with it.
    #[tokio::test]
    async fn stores_a_name_of_maximal_length() {
        let dir = temp_dir("long");
        let name = format!("{}.txt", "n".repeat(250));
        let path = write_new(&dir, &name, &mut &b"data"[..], never()).await;
        let entries = entries(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        let path = path.unwrap();
        assert_eq!(path, dir.join(&name));
        assert_eq!(entries, [std::ffi::OsString::from(&name)]);
    }

    /// A second upload of a name near NAME_MAX is numbered, not refused.
    #[tokio::test]
    async fn a_long_name_is_numbered_too() {
        let dir = temp_dir("long-twice");
        let name = format!("{}.txt", "n".repeat(248));
        let first = write_new(&dir, &name, &mut &b"1"[..], never()).await;
        let second = write_new(&dir, &name, &mut &b"2"[..], never()).await;
        let count = entries(&dir).len();
        let _ = std::fs::remove_dir_all(&dir);
        let (first, second) = (first.unwrap(), second.unwrap());
        assert_ne!(first, second);
        assert!(second.file_name().unwrap().len() <= NAME_MAX);
        assert_eq!(count, 2);
    }

    /// Yields `data`, then fails.
    struct FailingReader(Option<&'static [u8]>);

    impl tokio::io::AsyncRead for FailingReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            match self.0.take() {
                Some(data) => {
                    buf.put_slice(data);
                    std::task::Poll::Ready(Ok(()))
                }
                None => std::task::Poll::Ready(Err(std::io::Error::other("read failed"))),
            }
        }
    }

    /// A failed read stores nothing and leaves no temp file.
    #[tokio::test]
    async fn a_failed_read_stores_nothing() {
        let dir = temp_dir("fail");
        let result = write_new(&dir, "a.txt", &mut FailingReader(Some(b"part")), never()).await;
        let entries = entries(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(result.is_err());
        assert!(entries.is_empty(), "{entries:?}");
    }

    /// A signal during the upload stores nothing and leaves no temp file.
    #[tokio::test]
    async fn an_interrupted_upload_stores_nothing() {
        let dir = temp_dir("signal");
        let result = write_new(&dir, "a.txt", &mut PendingReader, async {
            nix::libc::SIGHUP
        })
        .await;
        let entries = entries(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        let error = result.unwrap_err();
        let interrupted = error
            .downcast_ref::<Interrupted>()
            .expect("not Interrupted");
        assert_eq!(interrupted.signal, nix::libc::SIGHUP);
        assert!(error.to_string().contains("SIGHUP"), "{error}");
        assert!(entries.is_empty(), "{entries:?}");
    }

    /// Yields `data`, then ends and fires `ended`.
    struct EndingReader {
        data: &'static [u8],
        ended: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl tokio::io::AsyncRead for EndingReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if self.data.is_empty() {
                if let Some(ended) = self.ended.take() {
                    let _ = ended.send(());
                }
            } else {
                let n = self.data.len().min(buf.remaining());
                buf.put_slice(&self.data[..n]);
                self.data = &self.data[n..];
            }
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Opens a temp file in a new `dir` holding `data`, as `write_new` has it
    /// once stdin has ended.
    async fn copied(label: &str, data: &[u8]) -> (PathBuf, PathBuf, tokio::fs::File) {
        let dir = temp_dir(label);
        std::fs::create_dir_all(&dir).unwrap();
        let temp = dir.join(format!(".put.{}.test.part", std::process::id()));
        std::fs::write(&temp, data).unwrap();
        let file = tokio::fs::OpenOptions::new()
            .append(true)
            .open(&temp)
            .await
            .unwrap();
        (dir, temp, file)
    }

    /// A signal that is pending when the flush and `sync_all` run (stdin
    /// has ended and all data is in the temp file) stores nothing: whether
    /// it wins over the sync or is seen by the check right after it, no link
    /// is made.
    #[tokio::test]
    async fn a_signal_during_the_sync_stores_nothing() {
        let (dir, temp, file) = copied("signal-sync", b"data").await;
        let interrupted = std::pin::pin!(std::future::ready(nix::libc::SIGTERM));
        let result = store(file, &temp, &dir, "a.txt", interrupted).await;
        let entries = entries(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        let error = result.unwrap_err();
        let interrupted = error
            .downcast_ref::<Interrupted>()
            .expect("not Interrupted");
        assert_eq!(interrupted.signal, nix::libc::SIGTERM);
        assert_eq!(
            entries,
            [temp.file_name().unwrap().to_os_string()],
            "something was linked"
        );
    }

    /// With no signal, the synced temp file is linked under the name.
    #[tokio::test]
    async fn the_synced_upload_is_linked() {
        let (dir, temp, file) = copied("store", b"data").await;
        let interrupted = std::pin::pin!(never());
        let result = store(file, &temp, &dir, "a.txt", interrupted).await;
        let stored = result
            .as_ref()
            .ok()
            .map(|path| std::fs::read(path).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(result.unwrap(), dir.join("a.txt"));
        assert_eq!(stored.unwrap(), b"data");
    }

    /// A signal that comes in once stdin has ended, before the file is linked
    /// into place, still stores nothing. (A smoke test through `write_new`;
    /// `a_signal_during_the_sync_stores_nothing` pins the window down.)
    #[tokio::test]
    async fn a_signal_after_the_end_of_stdin_stores_nothing() {
        let dir = temp_dir("signal-late");
        let (ended, end) = tokio::sync::oneshot::channel();
        let mut input = EndingReader {
            data: b"data",
            ended: Some(ended),
        };
        let result = write_new(&dir, "a.txt", &mut input, async {
            end.await.unwrap();
            nix::libc::SIGTERM
        })
        .await;
        let entries = entries(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        let error = result.unwrap_err();
        let interrupted = error
            .downcast_ref::<Interrupted>()
            .expect("not Interrupted");
        assert_eq!(interrupted.signal, nix::libc::SIGTERM);
        assert!(entries.is_empty(), "{entries:?}");
    }

    /// Never yields anything.
    struct PendingReader;

    impl tokio::io::AsyncRead for PendingReader {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    /// Temp files of `put`s that are gone are swept; live ones stay.
    #[tokio::test]
    async fn stale_temp_files_are_swept() {
        let dir = temp_dir("sweep");
        std::fs::create_dir_all(&dir).unwrap();
        let stale = ".put.999999999.abc.part";
        let live = format!(".put.{}.def.part", std::process::id());
        for name in [stale, live.as_str(), ".put.x.part", "keep.part"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        write_new(&dir, "a.txt", &mut &b"data"[..], never())
            .await
            .unwrap();
        let entries = entries(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        let names: Vec<_> = entries.iter().map(|n| n.to_string_lossy()).collect();
        assert_eq!(names, [live.as_str(), ".put.x.part", "a.txt", "keep.part"]);
    }

    #[test]
    fn part_owners_are_read_from_temp_names() {
        assert_eq!(part_owner(".put.42.abc.part"), Some(42));
        assert_eq!(part_owner(".put.42..part"), None);
        assert_eq!(part_owner(".put.x.y.part"), None);
        assert_eq!(part_owner("a.txt"), None);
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
        assert!(validate_name("a\nb").is_err());
        assert!(validate_name("a\0b").is_err());
        assert!(validate_name("tab\there").is_err());
        assert!(validate_name("é ü.txt").is_ok());
    }
}
