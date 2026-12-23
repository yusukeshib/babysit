//! Reading a session's `output.log` from its end: the whole text or its last
//! lines, as `babysit log` prints them. Shared by the client (which reads the
//! file directly) and the worker's `log` request (kept for older clients), so
//! both read only the tail of a large log instead of all of it.

use crate::control::last_n_lines;
use anyhow::Result;
use regex::Regex;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::PathBuf;

/// Block size for reading the log backwards.
const BLOCK: usize = 64 * 1024;

/// Capture-time rows `[start, length, unix_ms]` of the sidecar at `path`
/// (`output.timestamps.jsonl`) that overlap raw bytes `[from, to)`, clipped
/// to that range. The sidecar is optional metadata: a missing or unreadable
/// one has no rows, and lines that are partial, malformed or not UTF-8 are
/// skipped.
///
/// The session's single writer appends rows in raw-offset order, and this
/// relies on it: the first row that can overlap `from` is found by a binary
/// search over the file, and the scan stops at the first row that starts at
/// or after `to`, so the cost depends on the rows in the range, not on the
/// age of the session. A sidecar with out-of-order rows (corruption) can lose
/// rows near them: a probe can land on one and skip past rows that overlap
/// the range. Within the scan, a row that starts before the previous row
/// ends is skipped.
pub(crate) async fn capture_rows(path: PathBuf, from: u64, to: u64) -> Vec<[u64; 3]> {
    tokio::task::spawn_blocking(move || {
        let file = File::open(&path).ok()?;
        capture_rows_in(&mut BufReader::new(file), from, to).ok()
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_default()
}

/// Below this many bytes of sidecar, [`capture_rows`] scans instead of
/// searching further.
const ROW_SCAN_SPAN: u64 = 16 * 1024;

/// How far a binary-search probe reads for a valid row before giving up.
const ROW_PROBE_LIMIT: u64 = 64 * 1024;

fn capture_rows_in(
    reader: &mut BufReader<File>,
    from: u64,
    to: u64,
) -> std::io::Result<Vec<[u64; 3]>> {
    let mut clip = RowClip::new(from, to);
    if from >= to {
        return Ok(clip.rows);
    }
    let len = reader.get_ref().metadata()?.len();
    // Invariant: every row on a line that starts before the first line start
    // at or after `lo` ends at or before `from`.
    let (mut lo, mut hi) = (0u64, len);
    while hi - lo > ROW_SCAN_SPAN {
        let mid = lo + (hi - lo) / 2;
        match first_row_from(reader, mid)? {
            Some(end) if end <= from => lo = mid,
            // Unknown (no valid row nearby) is treated like "too late": the
            // scan below then starts earlier, never later.
            _ => hi = mid,
        }
    }
    seek_line_start(reader, lo)?;
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 || !clip.line(trim_lf(&line)) {
            break;
        }
    }
    Ok(clip.rows)
}

/// Position `reader` at the first line start at or after `pos`.
fn seek_line_start(reader: &mut BufReader<File>, pos: u64) -> std::io::Result<()> {
    if pos == 0 {
        reader.seek(SeekFrom::Start(0))?;
    } else {
        // The byte before `pos` is part of the line to skip (or its LF).
        reader.seek(SeekFrom::Start(pos - 1))?;
        reader.skip_until(b'\n')?;
    }
    Ok(())
}

/// The end (`start + length`) of the first valid row on a line that starts at
/// or after `pos`, within [`ROW_PROBE_LIMIT`] bytes.
fn first_row_from(reader: &mut BufReader<File>, pos: u64) -> std::io::Result<Option<u64>> {
    seek_line_start(reader, pos)?;
    let mut line = Vec::new();
    let mut read = 0u64;
    while read < ROW_PROBE_LIMIT {
        line.clear();
        let n = (&mut *reader)
            .take(ROW_PROBE_LIMIT - read)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        read += n as u64;
        if let Some([start, length, _]) = parse_row(trim_lf(&line)) {
            return Ok(Some(start + length));
        }
    }
    Ok(None)
}

fn trim_lf(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\n").unwrap_or(line)
}

/// A sidecar line as a row with a nonzero length whose end does not
/// overflow.
fn parse_row(line: &[u8]) -> Option<[u64; 3]> {
    let row @ [start, length, _] = serde_json::from_slice::<[u64; 3]>(line).ok()?;
    (length > 0 && start.checked_add(length).is_some()).then_some(row)
}

/// Collects the rows of consecutive sidecar lines that overlap `[from, to)`.
struct RowClip {
    from: u64,
    to: u64,
    previous_end: u64,
    rows: Vec<[u64; 3]>,
}

impl RowClip {
    fn new(from: u64, to: u64) -> Self {
        RowClip {
            from,
            to,
            previous_end: 0,
            rows: Vec::new(),
        }
    }

    /// Take one line (without its LF). False once a row starts at or after
    /// `to`: every later row that is kept starts after it.
    fn line(&mut self, line: &[u8]) -> bool {
        let Some([start, length, time]) = parse_row(line) else {
            return true;
        };
        if start < self.previous_end {
            return true;
        }
        let end = start + length;
        self.previous_end = end;
        if start >= self.to {
            return false;
        }
        let (clipped_start, clipped_end) = (start.max(self.from), end.min(self.to));
        if clipped_start < clipped_end {
            self.rows
                .push([clipped_start, clipped_end - clipped_start, time]);
        }
        true
    }
}

/// The line that stands for `len` bytes of lost output (a hole in the log,
/// see [`crate::rawlog::read_gaps`]) in the text of the log.
pub(crate) fn lost_line(len: u64) -> String {
    format!("[babysit: {len} bytes of output were lost here]")
}

/// The text of the log at `path` (ANSI escapes stripped unless `raw`), only
/// the lines matching `grep` if given, and only the last `tail` of those if
/// given. Also returns the raw length the text was read from: its length was
/// taken first, so `--since` that length continues without a gap or overlap.
/// A missing log is empty. A lost range is one [`lost_line`] of its own; its
/// hole is not read.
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
        let gaps = crate::rawlog::read_gaps(&path)?;
        let start = match tail {
            Some(n) => tail_start_matching(&mut file, len, &gaps, n, raw, grep.as_ref())?,
            None => 0,
        };
        let mut text = String::new();
        let mut pos = start;
        for (from, to) in segments(&gaps, start, len) {
            if from > pos {
                // The lost range `[pos, from)`.
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&lost_line(from - pos));
                text.push('\n');
            }
            file.seek(SeekFrom::Start(from))?;
            let mut bytes = Vec::with_capacity((to - from) as usize);
            (&mut file).take(to - from).read_to_end(&mut bytes)?;
            text.push_str(&decode(&bytes, raw));
            pos = to;
        }
        let text = grep_filter(text, grep.as_ref());
        let text = match tail {
            Some(n) => last_n_lines(&text, n),
            None => text,
        };
        Ok((text, len))
    })
    .await?
}

/// The parts of `[from, to)` outside the lost ranges `gaps` (sorted, merged;
/// a range only counts once the log reaches its end, i.e. once it is a hole),
/// in order. A lost range not made into a hole yet ends the log.
fn segments(gaps: &[(u64, u64)], from: u64, to: u64) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut pos = from;
    for &(start, end) in gaps {
        if end <= pos {
            continue;
        }
        if start >= to {
            break;
        }
        if start > pos {
            out.push((pos, start));
        }
        if end > to {
            return out;
        }
        pos = end;
    }
    if pos < to {
        out.push((pos, to));
    }
    out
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
        let gaps = crate::rawlog::read_gaps(&path)?;
        Ok(tail_start_matching(
            &mut file,
            len,
            &gaps,
            n,
            raw,
            grep.as_ref(),
        )?)
    })
    .await?
}

/// [`tail_start`] counting only lines that [`grep_filter`] would keep.
fn tail_start_matching(
    file: &mut File,
    len: u64,
    gaps: &[(u64, u64)],
    n: usize,
    raw: bool,
    grep: Option<&Regex>,
) -> std::io::Result<u64> {
    let keep = grep.map(|re| move |line: &[u8]| re.is_match(&decode_line(line, raw)));
    tail_start(file, len, gaps, n, keep.as_ref().map(|k| k as LineFilter))
}

/// Decides whether a line (without its `\n`) counts.
type LineFilter<'a> = &'a dyn Fn(&[u8]) -> bool;

/// Where the last `n` lines of the first `len` bytes of `file` start (with
/// `keep`, the last `n` lines it accepts; it sees a line without its `\n`).
/// A final `\n` ends the last line rather than starting an empty one, as in
/// [`last_n_lines`]. Reads backwards from `len` in blocks, so the cost is
/// proportional to the part of the log that holds those lines. A lost range
/// in `gaps` ends the line before it and is a line of its own (its
/// [`lost_line`]); its hole is not read.
fn tail_start(
    file: &mut File,
    len: u64,
    gaps: &[(u64, u64)],
    n: usize,
    keep: Option<LineFilter>,
) -> std::io::Result<u64> {
    if n == 0 {
        return Ok(len);
    }
    let parts = segments(gaps, 0, len);
    let mut found = 0usize;
    let mut block = vec![0u8; BLOCK];
    for (index, &(lo, hi)) in parts.iter().enumerate().rev() {
        // The bytes of the current line that came from later blocks; only
        // kept when `keep` needs a line's content.
        let mut carry: VecDeque<u8> = VecDeque::new();
        let mut pos = hi;
        while pos > lo {
            let start = pos.saturating_sub(BLOCK as u64).max(lo);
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
                if at + 1 < hi {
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
        if lo == 0 {
            return Ok(0);
        }
        // The line that starts at `lo`, after a lost range, then the range.
        let line: Vec<u8> = carry.into_iter().collect();
        if keep.is_none_or(|keep| keep(&line)) {
            found += 1;
            if found == n {
                return Ok(lo);
            }
        }
        let gap_start = if index == 0 { 0 } else { parts[index - 1].1 };
        if keep.is_none_or(|keep| keep(lost_line(lo - gap_start).as_bytes())) {
            found += 1;
            if found == n {
                return Ok(gap_start);
            }
        }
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
                    tail_start(&mut file, text.len() as u64, &[], n, None).unwrap(),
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
        let start = tail_start(&mut file, len, &[], 3, Some(&hit)).unwrap();
        assert!(text[start as usize..].starts_with("18000 hit\n"));
        assert_eq!(
            tail_start(&mut file, len, &[], 1, Some(&hit)).unwrap(),
            len - 8
        );
        assert_eq!(tail_start(&mut file, len, &[], 100, Some(&hit)).unwrap(), 0);
        std::fs::remove_file(path).unwrap();
    }

    /// [`capture_rows`] by a full scan of the sidecar bytes.
    fn clip_all(sidecar: &[u8], from: u64, to: u64) -> Vec<[u64; 3]> {
        let mut clip = RowClip::new(from, to);
        for line in sidecar.split(|&b| b == b'\n') {
            clip.line(line);
        }
        clip.rows
    }

    #[tokio::test]
    async fn capture_rows_are_clipped_and_skip_bad_lines() {
        let sidecar =
            b"[0,5,100]\n[5,5,200]\nnot json\n[3,1,250]\n[7\xff,1,1]\n\xff\n[10,5,300]\n[15,2";
        let (path, _) = temp_file("rows", sidecar);
        let rows = |from, to| capture_rows(path.clone(), from, to);
        assert_eq!(
            rows(3, 12).await,
            vec![[3, 2, 100], [5, 5, 200], [10, 2, 300]]
        );
        assert_eq!(rows(0, 100).await.len(), 3);
        assert!(rows(20, 30).await.is_empty());
        assert!(rows(4, 4).await.is_empty());
        std::fs::remove_file(&path).unwrap();
        assert!(rows(0, 100).await.is_empty());
    }

    #[tokio::test]
    async fn capture_rows_search_matches_a_full_scan() {
        // A pseudo-random sidecar: monotonic rows with gaps, and junk lines.
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let mut sidecar = Vec::new();
        let mut offset = 0u64;
        for i in 0..20_000u64 {
            match next(50) {
                0 => sidecar.extend_from_slice(b"junk \xff\xfe\n"),
                1 => sidecar.extend_from_slice(b"[1,2\n"),
                _ => {
                    offset += next(3) * next(100);
                    let length = 1 + next(4000);
                    sidecar.extend(format!("[{offset},{length},{}]\n", 1_000 + i).bytes());
                    offset += length;
                }
            }
        }
        sidecar.extend_from_slice(b"[99999999,5");
        let (path, _) = temp_file("rows-search", &sidecar);
        for _ in 0..300 {
            let from = next(offset + 100);
            let to = from + next(offset / 50 + 1);
            assert_eq!(
                capture_rows(path.clone(), from, to).await,
                clip_all(&sidecar, from, to),
                "from {from}, to {to}"
            );
        }
        for (from, to) in [(0, 1), (0, offset), (offset - 1, offset + 1), (0, u64::MAX)] {
            assert_eq!(
                capture_rows(path.clone(), from, to).await,
                clip_all(&sidecar, from, to),
                "from {from}, to {to}"
            );
        }
        std::fs::remove_file(&path).unwrap();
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

    /// The text of a log skips a hole: the lost range is one line of its
    /// own, and `--tail` counts it as one, never reading the hole.
    #[tokio::test]
    async fn text_and_tail_show_a_lost_range_as_one_line() {
        let dir = std::env::temp_dir().join(format!(
            "babysit-logfile-gap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("output.log");
        let mut bytes = b"one\ntw".to_vec();
        bytes.extend([0; 5]);
        bytes.extend(b"o\nthree\n");
        std::fs::write(&path, &bytes).unwrap();
        std::fs::write(crate::rawlog::gaps_path(&path), "[6,11]\n").unwrap();
        let lost = lost_line(5);
        let (text, len) = read_log_text(path.clone(), None, false, None)
            .await
            .unwrap();
        assert_eq!(text, format!("one\ntw\n{lost}\no\nthree\n"));
        assert_eq!(len, 19);
        for (n, start, expected) in [
            (1, 13, "three\n".to_string()),
            (2, 11, "o\nthree\n".to_string()),
            (3, 6, format!("{lost}\no\nthree\n")),
            (4, 4, format!("tw\n{lost}\no\nthree\n")),
        ] {
            assert_eq!(
                tail_offset(path.clone(), n, false, None).await.unwrap(),
                start,
                "{n}"
            );
            let (text, _) = read_log_text(path.clone(), Some(n), false, None)
                .await
                .unwrap();
            assert_eq!(text, expected, "{n}");
        }
        let grep = Regex::new("lost").unwrap();
        let (text, _) = read_log_text(path.clone(), Some(5), false, Some(grep))
            .await
            .unwrap();
        assert_eq!(text, format!("{lost}\n"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
