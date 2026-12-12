//! Reading a session's `output.log` from its end: the whole text or its last
//! lines, as `babysit log` prints them. Shared by the client (which reads the
//! file directly) and the worker's `log` request (kept for older clients), so
//! both read only the tail of a large log instead of all of it.

use crate::control::last_n_lines;
use anyhow::Result;
use regex::Regex;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

/// Block size for reading the log backwards.
const BLOCK: usize = 64 * 1024;

/// The text of the log at `path` (ANSI escapes stripped unless `raw`), only
/// the lines matching `grep` if given, and only the last `tail` of those if
/// given. Also returns the raw length the text was read from: its length was
/// taken first, so `--since` that length continues without a gap or overlap.
/// A missing log is empty.
pub(crate) async fn read_log_text(
    path: PathBuf,
    tail: Option<usize>,
    raw: bool,
    grep: Option<Regex>,
) -> Result<(String, u64)> {
    tokio::task::spawn_blocking(move || {
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok((String::new(), 0));
            }
            Err(e) => return Err(e.into()),
        };
        let len = file.metadata()?.len();
        let start = match tail {
            Some(n) => tail_start_matching(&mut file, len, n, raw, grep.as_ref())?,
            None => 0,
        };
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::with_capacity((len - start) as usize);
        (&mut file).take(len - start).read_to_end(&mut bytes)?;
        let text = grep_filter(decode(&bytes, raw), grep.as_ref());
        let text = match tail {
            Some(n) => last_n_lines(&text, n),
            None => text,
        };
        Ok((text, len))
    })
    .await?
}

/// The raw offset where the last `n` lines of the log at `path` start (of
/// those matching `grep`, if given). A missing log starts at 0.
pub(crate) async fn tail_offset(
    path: PathBuf,
    n: usize,
    raw: bool,
    grep: Option<Regex>,
) -> Result<u64> {
    tokio::task::spawn_blocking(move || {
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        let len = file.metadata()?.len();
        Ok(tail_start_matching(&mut file, len, n, raw, grep.as_ref())?)
    })
    .await?
}

/// [`tail_start`] counting only lines that [`grep_filter`] would keep.
fn tail_start_matching(
    file: &mut File,
    len: u64,
    n: usize,
    raw: bool,
    grep: Option<&Regex>,
) -> std::io::Result<u64> {
    let keep = grep.map(|re| move |line: &[u8]| re.is_match(&decode_line(line, raw)));
    tail_start(file, len, n, keep.as_ref().map(|k| k as LineFilter))
}

/// Decides whether a line (without its `\n`) counts.
type LineFilter<'a> = &'a dyn Fn(&[u8]) -> bool;

/// Where the last `n` lines of the first `len` bytes of `file` start (with
/// `keep`, the last `n` lines it accepts; it sees a line without its `\n`).
/// A final `\n` ends the last line rather than starting an empty one, as in
/// [`last_n_lines`]. Reads backwards from `len` in blocks, so the cost is
/// proportional to the part of the log that holds those lines.
fn tail_start(
    file: &mut File,
    len: u64,
    n: usize,
    keep: Option<LineFilter>,
) -> std::io::Result<u64> {
    if n == 0 {
        return Ok(len);
    }
    let mut found = 0usize;
    // The bytes of the current line that came from later blocks; only kept
    // when `keep` needs a line's content.
    let mut carry: VecDeque<u8> = VecDeque::new();
    let mut block = vec![0u8; BLOCK];
    let mut pos = len;
    while pos > 0 {
        let start = pos.saturating_sub(BLOCK as u64);
        let size = (pos - start) as usize;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut block[..size])?;
        let chunk = &block[..size];
        // End (in `chunk`) of the part of the current line in this block.
        let mut line_end = size;
        for i in (0..size).rev() {
            if chunk[i] != b'\n' {
                continue;
            }
            let at = start + i as u64;
            if at + 1 < len {
                // A line starts after this `\n`.
                let accepted = match keep {
                    None => true,
                    Some(keep) => {
                        let mut line = Vec::with_capacity(line_end - (i + 1) + carry.len());
                        line.extend_from_slice(&chunk[i + 1..line_end]);
                        line.extend(carry.iter());
                        keep(&line)
                    }
                };
                if accepted {
                    found += 1;
                    if found == n {
                        return Ok(at + 1);
                    }
                }
            }
            carry.clear();
            line_end = i;
        }
        if keep.is_some() {
            for &b in chunk[..line_end].iter().rev() {
                carry.push_front(b);
            }
        }
        pos = start;
    }
    Ok(0)
}

/// `bytes` as text: lossy UTF-8, with ANSI escapes stripped unless `raw`.
pub(crate) fn decode(bytes: &[u8], raw: bool) -> String {
    if raw {
        String::from_utf8_lossy(bytes).into_owned()
    } else {
        String::from_utf8_lossy(&strip_ansi_escapes::strip(bytes)).into_owned()
    }
}

/// One line as [`grep_filter`] sees it.
fn decode_line(line: &[u8], raw: bool) -> String {
    let mut text = decode(line, raw);
    if text.ends_with('\r') {
        text.pop();
    }
    text
}

/// Keep only lines matching `re` (no-op when `re` is None). Each kept line is
/// terminated with a newline.
pub(crate) fn grep_filter(text: String, re: Option<&Regex>) -> String {
    let Some(re) = re else { return text };
    let mut out = String::new();
    for line in text.lines() {
        if re.is_match(line) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn temp_file(label: &str, contents: &[u8]) -> (PathBuf, File) {
        let path = std::env::temp_dir().join(format!(
            "babysit-logfile-{label}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let mut file = File::create(&path).unwrap();
        file.write_all(contents).unwrap();
        (path.clone(), File::open(&path).unwrap())
    }

    /// The start offset of `last_n_lines` computed over the whole text.
    fn expected_start(text: &[u8], n: usize) -> u64 {
        let text = std::str::from_utf8(text).unwrap();
        (text.len() - last_n_lines(text, n).len()) as u64
    }

    #[test]
    fn tail_start_matches_last_n_lines_across_blocks() {
        let mut long = String::new();
        for i in 0..30_000 {
            long.push_str(&format!("line {i}\n"));
            if i % 7_000 == 0 {
                // A line longer than a block.
                long.push_str(&"x".repeat(BLOCK * 2 + 3));
                long.push('\n');
            }
        }
        let cases: Vec<Vec<u8>> = vec![
            b"".to_vec(),
            b"\n".to_vec(),
            b"\n\n\n".to_vec(),
            b"a".to_vec(),
            b"a\nb\nc\n".to_vec(),
            b"a\nb\nc".to_vec(),
            long.clone().into_bytes(),
            format!("{long}partial").into_bytes(),
        ];
        for (index, text) in cases.iter().enumerate() {
            let (path, mut file) = temp_file(&format!("tail-{index}"), text);
            for n in [0, 1, 2, 3, 10, 7_001, 29_999, 40_000] {
                assert_eq!(
                    tail_start(&mut file, text.len() as u64, n, None).unwrap(),
                    expected_start(text, n),
                    "case {index}, n {n}"
                );
            }
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn tail_start_counts_only_kept_lines() {
        let mut text = String::new();
        for i in 0..20_000 {
            text.push_str(&format!(
                "{i} {}\n",
                if i % 1000 == 0 { "hit" } else { "miss" }
            ));
        }
        text.push_str("tail hit");
        let (path, mut file) = temp_file("keep", text.as_bytes());
        let hit = |line: &[u8]| line.ends_with(b"hit");
        let len = text.len() as u64;
        let start = tail_start(&mut file, len, 3, Some(&hit)).unwrap();
        assert!(text[start as usize..].starts_with("18000 hit\n"));
        assert_eq!(tail_start(&mut file, len, 1, Some(&hit)).unwrap(), len - 8);
        assert_eq!(tail_start(&mut file, len, 100, Some(&hit)).unwrap(), 0);
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn read_log_text_strips_greps_and_tails() {
        let text = b"\x1b[31mred\x1b[0m one\nplain two\n\x1b[1mbold three\x1b[0m\n";
        let (path, _) = temp_file("read", text);
        let read = |tail, raw, grep: Option<&str>| {
            read_log_text(
                path.clone(),
                tail,
                raw,
                grep.map(|g| Regex::new(g).unwrap()),
            )
        };
        assert_eq!(
            read(None, false, None).await.unwrap(),
            (
                "red one\nplain two\nbold three\n".to_string(),
                text.len() as u64
            )
        );
        assert_eq!(
            read(Some(2), false, None).await.unwrap().0,
            "plain two\nbold three\n"
        );
        assert_eq!(
            read(Some(1), true, None).await.unwrap().0,
            "\x1b[1mbold three\x1b[0m\n"
        );
        assert_eq!(
            read(Some(1), false, Some("e$")).await.unwrap().0,
            "bold three\n"
        );
        assert_eq!(
            read(Some(5), false, Some("^(red|bold)")).await.unwrap().0,
            "red one\nbold three\n"
        );
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            read(Some(5), false, None).await.unwrap(),
            (String::new(), 0)
        );
    }
}
