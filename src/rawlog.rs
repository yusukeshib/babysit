//! Reading byte ranges of a session's raw output log.
//!
//! Incremental readers (`log --since`, `log --follow`, `expect`) read the
//! append-only `output.log` from a raw byte offset. This module holds the
//! pieces they share:
//!
//! - [`safe_prefix_len`]: a trailing truncated UTF-8 char or unterminated ANSI
//!   escape is held back until the rest arrives, so no reader splits one
//!   (an escape run up to [`ESCAPE_HOLD_MAX`] bytes long).
//! - `--until`: a range ends just after the first LF at index `>= until - 1`,
//!   i.e. the line that holds byte `until - 1` is completed and no line that
//!   starts at or after `until` is read.
//! - `--skip-json` ([`SkipRule`], [`LineFilter`]): a complete JSONL line whose
//!   leading string members (dotted paths into nested objects) match a rule
//!   is replaced by a short marker line carrying the original length, so a
//!   reader keeps exact raw offsets without transferring the (possibly
//!   megabytes long) line.
//! - `--skip-partial` ([`LineOptions::skip_partial`]): a first line that
//!   starts before the read offset is replaced by one such marker for its
//!   bytes from the offset through its LF, for readers that start inside a
//!   line and drop its rest anyway.
//! - `--last-kept` ([`last_kept_start`]): a backward scan from `--until` for
//!   the latest line start from which the lines that are not skipped hold a
//!   given number of bytes; the bytes before it become one marker.
//!
//! The log is read in [`CHUNK`]-sized pieces; a range that ends early (at the
//! `--until` line) stops reading there instead of loading the file to EOF.

use anyhow::Result;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

/// Read size for the raw log.
pub const CHUNK: usize = 256 * 1024;

/// How much of a line's start `--skip-json` inspects.
pub const HEAD_LIMIT: usize = 1024;

/// The longest unterminated escape run an incremental reader holds back
/// (from its ESC to the end of what was read). Long enough for inline images
/// (`OSC 1337;File=`, kitty graphics); the same bound as `expect`'s largest
/// window. A longer run is output as it is, so a stray escape start (a
/// program killed mid-write, binary output) neither stalls a reader forever
/// nor makes it keep the rest of the log in memory.
pub const ESCAPE_HOLD_MAX: usize = 64 << 20;

/// One `--skip-json K=V[,K=V...]` flag: a line matches when it has every `K`
/// with exactly the string value `V`. A dotted `K` such as `message.role`
/// names a member of a nested object: the keys on the path joined by `.`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkipRule {
    pairs: Vec<(String, String)>,
}

impl std::str::FromStr for SkipRule {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut pairs = Vec::new();
        for part in s.split(',') {
            let Some((k, v)) = part.split_once('=') else {
                return Err(format!("expected K=V, got {part:?}"));
            };
            if k.is_empty() {
                return Err(format!("empty key in {part:?}"));
            }
            pairs.push((k.to_string(), v.to_string()));
        }
        Ok(SkipRule { pairs })
    }
}

impl SkipRule {
    fn matches(&self, members: &[Member]) -> bool {
        self.pairs.iter().all(|(k, v)| {
            members
                .iter()
                .any(|m| m.value == v.as_bytes() && path_is(k.as_bytes(), &m.path))
        })
    }
}

/// A string member recorded by the head scanner: the keys from the top-level
/// object down to it, and its raw value.
struct Member<'a> {
    path: Vec<&'a [u8]>,
    value: &'a [u8],
}

/// True if `key` is the keys of `path` joined by `.`.
fn path_is(key: &[u8], path: &[&[u8]]) -> bool {
    let mut rest = key;
    for (i, seg) in path.iter().enumerate() {
        if i > 0 {
            match rest.split_first() {
                Some((b'.', r)) => rest = r,
                _ => return false,
            }
        }
        match rest.strip_prefix(*seg) {
            Some(r) => rest = r,
            None => return false,
        }
    }
    rest.is_empty()
}

/// Which lines a [`LineFilter`] replaces by skip markers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineOptions {
    /// `--skip-json`: complete lines whose head matches one rule.
    pub skip_json: Vec<SkipRule>,
    /// `--skip-partial`: the first line, when the read starts inside it.
    pub skip_partial: bool,
}

impl LineOptions {
    /// True if some line may be replaced, i.e. the filter needs to know
    /// whether the read starts at a line start.
    fn is_active(&self) -> bool {
        self.skip_partial || !self.skip_json.is_empty()
    }
}

impl From<Vec<SkipRule>> for LineOptions {
    fn from(skip_json: Vec<SkipRule>) -> Self {
        LineOptions {
            skip_json,
            skip_partial: false,
        }
    }
}

/// The marker line that replaces a skipped line of `len` bytes (including its
/// LF): `ESC _ babysit-skip:<len> ESC \` followed by LF.
pub fn marker(len: u64) -> Vec<u8> {
    format!("\x1b_babysit-skip:{len}\x1b\\\n").into_bytes()
}

/// What a reader outputs for `len` bytes of output lost to a write failure
/// (a hole in the log): `ESC _ babysit-lost:<len> ESC \`, without an LF
/// (the bytes around it may belong to one line).
pub fn lost_marker(len: u64) -> Vec<u8> {
    format!("\x1b_babysit-lost:{len}\x1b\\").into_bytes()
}

/// The file listing the lost ranges of the log at `log`.
pub fn gaps_path(log: &Path) -> std::path::PathBuf {
    log.with_extension("gaps.jsonl")
}

/// The lost ranges `[start, end)` of the log at `log`, sorted and merged.
/// Each is a hole in the log (once the log reaches its end), listed as a
/// `[start,end]` row in [`gaps_path`]. Lines that do not parse (a torn last
/// row) are ignored; no file means no gaps.
pub fn read_gaps(log: &Path) -> std::io::Result<Vec<(u64, u64)>> {
    let text = match std::fs::read_to_string(gaps_path(log)) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut gaps: Vec<(u64, u64)> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<(u64, u64)>(line).ok())
        .filter(|(start, end)| start < end)
        .collect();
    gaps.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(gaps.len());
    for (start, end) in gaps {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    Ok(merged)
}

/// [`read_gaps`] off the runtime.
async fn read_gaps_async(log: &Path) -> Result<Vec<(u64, u64)>> {
    let log = log.to_path_buf();
    Ok(tokio::task::spawn_blocking(move || read_gaps(&log)).await??)
}

/// What the start of a line says about `--skip-json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Head {
    /// Some rule matches; more bytes cannot change that.
    Match,
    /// No rule matches, and more bytes cannot change that.
    NoMatch,
    /// The line is incomplete and its head does not decide yet.
    Undecided,
}

/// Judge a line from its first bytes. `line` starts at the line start and may
/// be incomplete (no LF yet); only its first [`HEAD_LIMIT`] bytes, up to the
/// first LF, are read.
///
/// The line must begin (after optional ASCII whitespace) with `{`. Its leading
/// members are read in order: a member whose key and value are JSON strings
/// without escapes is recorded; other string members and number, `true`,
/// `false` and `null` values are skipped over. An object value is descended
/// into, its members recorded under the path `parent.key` (recursively); when
/// it ends, the scan continues with the members after it. Below a key with an
/// escape nothing is recorded. The scan stops at the first array value, the
/// end of the top-level object, or anything unparsable, at any level.
pub fn scan_head(rules: &[SkipRule], line: &[u8]) -> Head {
    let limited = &line[..line.len().min(HEAD_LIMIT)];
    let (bytes, complete) = match limited.iter().position(|&b| b == b'\n') {
        Some(lf) => (&limited[..lf], true),
        None => (limited, line.len() >= HEAD_LIMIT),
    };
    let mut members = Vec::new();
    let stop = scan_members(bytes, &mut members);
    if rules.iter().any(|r| r.matches(&members)) {
        Head::Match
    } else if stop == Stop::OutOfData && !complete {
        Head::Undecided
    } else {
        Head::NoMatch
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Stop {
    /// The scan reached a definite end.
    Final,
    /// The bytes ran out mid-scan.
    OutOfData,
}

struct Cursor<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Cursor<'a> {
    fn skip_ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    /// A string starting at the current `"`. Returns its raw contents and
    /// whether it holds an escape.
    fn string(&mut self) -> Result<(&'a [u8], bool), Stop> {
        let start = self.i + 1;
        let mut j = start;
        let mut escaped = false;
        while j < self.b.len() {
            match self.b[j] {
                b'"' => {
                    self.i = j + 1;
                    return Ok((&self.b[start..j], escaped));
                }
                b'\\' => {
                    escaped = true;
                    j += 2;
                }
                _ => j += 1,
            }
        }
        Err(Stop::OutOfData)
    }
}

fn scan_members<'a>(b: &'a [u8], members: &mut Vec<Member<'a>>) -> Stop {
    let mut c = Cursor { b, i: 0 };
    match scan_members_inner(&mut c, members) {
        Ok(()) => Stop::Final,
        Err(stop) => stop,
    }
}

fn need(c: &Cursor) -> Result<u8, Stop> {
    c.peek().ok_or(Stop::OutOfData)
}

fn scan_members_inner<'a>(c: &mut Cursor<'a>, members: &mut Vec<Member<'a>>) -> Result<(), Stop> {
    c.skip_ws();
    if need(c)? != b'{' {
        return Ok(());
    }
    scan_object(c, &mut Vec::new(), true, members).map(|_| ())
}

/// Scan the object starting at the current `{` whose keys from the top level
/// are `path`, recording its string members if `record`. `Ok(true)` if it
/// ended with `}`, `Ok(false)` if the scan stopped inside it.
fn scan_object<'a>(
    c: &mut Cursor<'a>,
    path: &mut Vec<&'a [u8]>,
    record: bool,
    members: &mut Vec<Member<'a>>,
) -> Result<bool, Stop> {
    c.i += 1;
    c.skip_ws();
    if need(c)? == b'}' {
        c.i += 1;
        return Ok(true);
    }
    loop {
        c.skip_ws();
        if need(c)? != b'"' {
            return Ok(false);
        }
        let (key, key_escaped) = c.string()?;
        c.skip_ws();
        if need(c)? != b':' {
            return Ok(false);
        }
        c.i += 1;
        c.skip_ws();
        match need(c)? {
            b'"' => {
                let (value, value_escaped) = c.string()?;
                if record && !key_escaped && !value_escaped {
                    let mut p = path.clone();
                    p.push(key);
                    members.push(Member { path: p, value });
                }
            }
            b'{' => {
                path.push(key);
                let closed = scan_object(c, path, record && !key_escaped, members);
                path.pop();
                if !closed? {
                    return Ok(false);
                }
            }
            b'-' | b'0'..=b'9' => {
                while matches!(
                    c.peek(),
                    Some(b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
                ) {
                    c.i += 1;
                }
                // A number may continue in bytes not read yet.
                need(c)?;
            }
            b't' | b'f' | b'n' => {
                let rest = &c.b[c.i..];
                let word: &[u8] = match rest[0] {
                    b't' => b"true",
                    b'f' => b"false",
                    _ => b"null",
                };
                let n = rest.len().min(word.len());
                if rest[..n] != word[..n] {
                    return Ok(false);
                }
                if n < word.len() {
                    return Err(Stop::OutOfData);
                }
                c.i += word.len();
            }
            // An array value ends the scan, as does anything else.
            _ => return Ok(false),
        }
        c.skip_ws();
        match need(c)? {
            b',' => c.i += 1,
            b'}' => {
                c.i += 1;
                return Ok(true);
            }
            _ => return Ok(false),
        }
    }
}

enum State {
    /// Bytes pass through until the end of the current line.
    Pass,
    /// At a known line start: buffering the line's head until it decides.
    Head(Vec<u8>),
    /// The current line is replaced (it matched, or it is the partial first
    /// line under `--skip-partial`); counting its bytes fed so far.
    Skip(u64),
}

/// Applies `--skip-json` and `--skip-partial` to a stream of raw log bytes fed
/// in order.
///
/// Without either every byte passes through. Output always corresponds to the
/// raw bytes `[start, committed())`: a held-back line (undecided head, or a
/// replaced line without its LF yet) is not part of it.
pub struct LineFilter {
    opts: LineOptions,
    state: State,
    pos: u64,
    committed: u64,
}

impl LineFilter {
    /// A filter for bytes starting at raw offset `start`. `line_start` tells
    /// whether `start` is a line start (it only matters with an active
    /// `opts`). If not, the first partial line passes through unchanged, or
    /// with `skip_partial` is replaced by one marker for its bytes from
    /// `start` through its LF.
    pub fn new(opts: LineOptions, start: u64, line_start: bool) -> Self {
        let state = if line_start {
            line_start_state(&opts)
        } else if opts.skip_partial {
            State::Skip(0)
        } else {
            State::Pass
        };
        LineFilter {
            opts,
            state,
            pos: start,
            committed: start,
        }
    }

    /// Start over at raw offset `start`, dropping any held-back line state, as
    /// [`LineFilter::new`] with the same options.
    fn restart(&mut self, start: u64, line_start: bool) {
        *self = LineFilter::new(std::mem::take(&mut self.opts), start, line_start);
    }

    /// True while the current line is being replaced: its bytes up to its LF
    /// are only counted, so they need not be held back for output.
    fn skipping(&self) -> bool {
        matches!(self.state, State::Skip(_))
    }

    /// Raw offset just after the bytes the output accounts for.
    pub fn committed(&self) -> u64 {
        self.committed
    }

    /// Stop judging the current unfinished line (no more bytes will come):
    /// it passes unchanged. A held head is appended to `out`; for a matched
    /// line whose bytes were not kept, returns the raw offset it starts at,
    /// and the caller appends the raw bytes from there to the current
    /// position. Either way the output then accounts for every byte fed.
    fn release(&mut self, out: &mut Vec<u8>) -> Option<u64> {
        let skipped = match std::mem::replace(&mut self.state, State::Pass) {
            State::Pass => None,
            State::Head(head) => {
                out.extend_from_slice(&head);
                None
            }
            State::Skip(n) => Some(self.pos - n),
        };
        self.committed = self.pos;
        skipped
    }

    fn line_start(&self) -> State {
        line_start_state(&self.opts)
    }

    pub fn feed(&mut self, mut input: &[u8], out: &mut Vec<u8>) {
        while !input.is_empty() {
            let lf = input.iter().position(|&b| b == b'\n');
            match &mut self.state {
                State::Pass => {
                    let take = lf.map_or(input.len(), |i| i + 1);
                    out.extend_from_slice(&input[..take]);
                    input = &input[take..];
                    self.pos += take as u64;
                    self.committed = self.pos;
                    if lf.is_some() {
                        self.state = self.line_start();
                    }
                }
                State::Head(head) => {
                    let room = HEAD_LIMIT - head.len();
                    let take = match lf {
                        Some(i) if i < room => i + 1,
                        _ => room.min(input.len()),
                    };
                    head.extend_from_slice(&input[..take]);
                    input = &input[take..];
                    self.pos += take as u64;
                    let ended = head.last() == Some(&b'\n');
                    match scan_head(&self.opts.skip_json, head) {
                        // Only an incomplete head shorter than HEAD_LIMIT is
                        // undecided, so `input` is empty now.
                        Head::Undecided => {}
                        Head::Match if ended => {
                            out.extend_from_slice(&marker(head.len() as u64));
                            self.committed = self.pos;
                            self.state = self.line_start();
                        }
                        Head::Match => self.state = State::Skip(head.len() as u64),
                        Head::NoMatch => {
                            out.extend_from_slice(head);
                            self.committed = self.pos;
                            self.state = if ended {
                                self.line_start()
                            } else {
                                State::Pass
                            };
                        }
                    }
                }
                State::Skip(n) => {
                    let take = lf.map_or(input.len(), |i| i + 1);
                    *n += take as u64;
                    input = &input[take..];
                    self.pos += take as u64;
                    if lf.is_some() {
                        out.extend_from_slice(&marker(*n));
                        self.committed = self.pos;
                        self.state = self.line_start();
                    }
                }
            }
        }
    }
}

/// The state at a known line start: judge its head under `--skip-json`.
fn line_start_state(opts: &LineOptions) -> State {
    if opts.skip_json.is_empty() {
        State::Pass
    } else {
        State::Head(Vec::new())
    }
}

/// Reads the raw log from an offset, through an optional `--until` end and a
/// [`LineFilter`]. Call [`RangeReader::pump`] again to continue after the log
/// grew (`--follow`, `expect`).
///
/// While the session runs, a trailing truncated UTF-8 char or unterminated
/// ANSI escape and (with skip rules or `skip_partial`) an unfinished last
/// line that could still be replaced are held back: [`RangeReader::offset`] stops before
/// them, and a later pump outputs them once complete. Once the session has
/// finished nothing more is coming, so a pump that reaches the end of its log
/// outputs them unchanged. An escape run held back for more than
/// [`ESCAPE_HOLD_MAX`] bytes is output unterminated.
pub struct RangeReader {
    filter: LineFilter,
    /// Bytes read but not fed yet (an unsafe tail); they end at `read_pos`.
    carry: Vec<u8>,
    /// Index in `carry` of the ESC of a held-back unterminated escape run.
    /// No other ESC follows it in `carry`.
    carry_esc: Option<usize>,
    /// [`ESCAPE_HOLD_MAX`]; smaller in tests.
    hold_max: usize,
    read_pos: u64,
    /// An LF at or after this offset ends the range.
    stop_lf_from: Option<u64>,
    done: bool,
    /// Output came from the worker's memory past the end of the log: a log
    /// shorter than `read_pos` is behind, not replaced.
    ahead_of_log: bool,
    /// Opened past the end of the log with skip rules: whether `since` is a
    /// line start is not known until the byte before it is.
    line_start_unknown: bool,
}

impl RangeReader {
    pub async fn open(
        path: &Path,
        since: u64,
        until: Option<u64>,
        opts: LineOptions,
    ) -> Result<Self> {
        // An offset past the end of the log is output the log writer has
        // not written yet (the worker has it), or the log was replaced: the
        // reader waits for the log or the worker to tell which.
        let ahead_of_log = match tokio::fs::metadata(path).await {
            Ok(m) => since > m.len(),
            Err(_) => since > 0,
        };
        let opts_active = opts.is_active();
        let mut done = false;
        let mut stop_lf_from = None;
        match until {
            None => {}
            Some(0) => done = true,
            Some(u) if u > since => stop_lf_from = Some(u - 1),
            Some(u) => {
                // The range may have ended before `since`: at an LF in
                // [u - 1, since - 1]. If not, the line that holds u - 1 runs
                // into `since`, and its first LF ends the range.
                if last_lf_before(path, since, u - 1).await?.is_some() {
                    done = true;
                } else {
                    stop_lf_from = Some(since);
                }
            }
        }
        let line_start = opts.is_active() && !ahead_of_log && at_line_start(path, since).await?;
        Ok(RangeReader {
            filter: LineFilter::new(opts, since, line_start),
            carry: Vec::new(),
            carry_esc: None,
            hold_max: ESCAPE_HOLD_MAX,
            read_pos: since,
            stop_lf_from,
            done,
            ahead_of_log,
            line_start_unknown: ahead_of_log && opts_active,
        })
    }

    /// Raw offset just after the bytes output so far.
    pub fn offset(&self) -> u64 {
        self.filter.committed()
    }

    /// Raw offset of the next byte to read from the file.
    pub fn read_pos(&self) -> u64 {
        self.read_pos
    }

    /// True once the `--until` end was reached; nothing more will be read.
    pub fn done(&self) -> bool {
        self.done
    }

    /// Read from the last position towards the current end of the log (or
    /// the `--until` end), at most `max` bytes, appending output to `out`.
    /// Returns whether the read stopped at `max` with more of the log
    /// available right away. `finished` tells that the session had finished
    /// before this call: then reaching the end of the log releases everything
    /// held back.
    pub async fn pump(
        &mut self,
        path: &Path,
        max: usize,
        finished: bool,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        if self.done {
            return Ok(false);
        }
        let mut f = match tokio::fs::File::open(path).await {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let len = f.metadata().await?.len();
        if self.ahead_of_log {
            if len >= self.read_pos {
                self.ahead_of_log = false;
                if self.line_start_unknown {
                    self.line_start_unknown = false;
                    let line_start = at_line_start(path, self.read_pos).await?;
                    self.filter.restart(self.read_pos, line_start);
                }
            } else if !finished {
                // The log has not caught up with what the worker has.
                return Ok(false);
            }
            // A finished session's log is complete: one shorter than
            // `read_pos` was replaced.
            self.ahead_of_log = false;
            self.line_start_unknown = false;
        }
        if len < self.read_pos {
            // The log was replaced by a shorter one: resume from its end, as
            // `open` does for an offset past the end.
            let line_start = self.filter.opts.is_active() && at_line_start(path, len).await?;
            self.filter.restart(len, line_start);
            self.carry.clear();
            self.carry_esc = None;
            self.read_pos = len;
        }
        let gaps = read_gaps_async(path).await?;
        let mut chunk = vec![0u8; CHUNK.min(max)];
        let mut read = 0usize;
        // Where reading stops for now: the end of the log, or the start of a
        // hole not made yet (its row is written before the hole).
        let mut avail = len;
        let mut seeked = None;
        while self.read_pos < avail && read < max {
            // Reading stops at a lost range: its bytes are a hole.
            let mut limit = avail;
            if let Some(&(start, end)) = gaps.iter().find(|(_, end)| self.read_pos < *end) {
                if start <= self.read_pos {
                    if len < end {
                        avail = self.read_pos;
                        break;
                    }
                    // What is held back ends where the output was lost.
                    self.release(path, out).await?;
                    out.extend_from_slice(&lost_marker(end - self.read_pos));
                    self.filter.restart(end, false);
                    self.read_pos = end;
                    continue;
                }
                limit = limit.min(start);
            }
            if seeked != Some(self.read_pos) {
                f.seek(std::io::SeekFrom::Start(self.read_pos)).await?;
            }
            let want = chunk
                .len()
                .min(max - read)
                .min((limit - self.read_pos) as usize);
            let n = f.read(&mut chunk[..want]).await?;
            if n == 0 {
                break;
            }
            read += n;
            seeked = Some(self.read_pos + n as u64);
            self.take(&chunk[..n], out);
            if self.done {
                return Ok(false);
            }
        }
        let more = self.read_pos < avail;
        if finished && !more {
            self.release(path, out).await?;
        }
        Ok(more)
    }

    /// Take `new`, the bytes at `read_pos`, through the `--until` end, the
    /// held-back tail and the filter.
    fn take(&mut self, new: &[u8], out: &mut Vec<u8>) {
        let held = self.carry.len();
        let base = self.read_pos - held as u64;
        // A long held-back escape that `new` neither ends nor follows by
        // another ESC stays held back entirely (what `split_tail` would
        // return), without rescanning it: keeps a very long unterminated
        // escape linear instead of quadratic in the chunk count.
        let still_held = self.carry_esc.is_some_and(|e| {
            held - e >= 3 && !new.contains(&0x1b) && !escape_terminated(self.carry[e + 1], new)
        });
        let mut buf = std::mem::take(&mut self.carry);
        buf.extend_from_slice(new);
        self.read_pos += new.len() as u64;
        if let Some(from) = self.stop_lf_from {
            // The carry was searched with the previous chunk.
            let start = (from.saturating_sub(base) as usize).max(held);
            if let Some(i) = buf
                .get(start..)
                .and_then(|rest| rest.iter().position(|&b| b == b'\n'))
            {
                self.filter.feed(&buf[..start + i + 1], out);
                self.done = true;
                return;
            }
        }
        // A line being replaced is only counted up to its LF, so none of
        // it is held back (an escape or UTF-8 char it splits is never
        // output): a long replaced line is never kept in memory.
        // A line that starts being replaced inside the safe prefix is
        // handled the same way on the next round. The rounds end: each
        // one consumes a whole line or the rest of `buf`, and after one
        // round past the held-back ESC, split_tail holds back at most a
        // truncated UTF-8 char.
        let mut fed = 0;
        let esc = loop {
            if self.filter.skipping() {
                let end = buf[fed..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(buf.len(), |i| fed + i + 1);
                self.filter.feed(&buf[fed..end], out);
                fed = end;
            }
            let (safe, esc) = if still_held && fed == 0 {
                (0, self.carry_esc)
            } else {
                let (safe, esc) = split_tail(&buf[fed..]);
                (fed + safe, esc.map(|e| fed + e))
            };
            self.filter.feed(&buf[fed..safe], out);
            fed = safe;
            if fed == buf.len() || !self.filter.skipping() {
                break esc;
            }
        };
        // An escape run held back too long is output as it is, except a
        // truncated UTF-8 char at its end. Whatever follows is judged
        // afresh. (`fed` is at most `e` here: the loop above ends
        // before the held-back ESC unless all of `buf` was fed.)
        let esc = match esc {
            Some(e) if buf.len() - e > self.hold_max => {
                let end = utf8_safe_end(&buf, buf.len());
                self.filter.feed(&buf[fed..end], out);
                fed = end;
                None
            }
            esc => esc,
        };
        buf.drain(..fed);
        self.carry = buf;
        self.carry_esc = esc.map(|e| e - fed);
    }

    /// Continue with `bytes`, the output at [`read_pos`](Self::read_pos)
    /// that the log does not have yet (from the worker's memory while the
    /// log writer is behind). The log gets the same bytes later; reading it
    /// continues after them.
    pub fn take_from_memory(&mut self, bytes: &[u8], out: &mut Vec<u8>) {
        if self.done || bytes.is_empty() {
            return;
        }
        self.ahead_of_log = true;
        self.line_start_unknown = false;
        self.take(bytes, out);
    }

    /// The offset of the byte that tells whether the read starts at a line
    /// start, while that is not known (see
    /// [`set_prev_byte`](Self::set_prev_byte)).
    pub fn prev_byte_needed(&self) -> Option<u64> {
        (self.line_start_unknown && self.read_pos > 0).then(|| self.read_pos - 1)
    }

    /// The byte before the start of the read, from the worker's memory.
    pub fn set_prev_byte(&mut self, byte: u8) {
        if self.line_start_unknown {
            self.line_start_unknown = false;
            self.filter.restart(self.read_pos, byte == b'\n');
        }
    }

    /// The worker's output ends before `read_pos`: the log was replaced by
    /// a shorter one. Continue from the end of the log.
    pub async fn resync(&mut self, path: &Path) -> Result<()> {
        let len = tokio::fs::metadata(path).await.map_or(0, |m| m.len());
        if len < self.read_pos {
            let line_start = self.filter.opts.is_active() && at_line_start(path, len).await?;
            self.filter.restart(len, line_start);
            self.carry.clear();
            self.carry_esc = None;
            self.read_pos = len;
        }
        self.ahead_of_log = false;
        self.line_start_unknown = false;
        Ok(())
    }

    /// The output from [`read_pos`](Self::read_pos) to `end` was lost (the
    /// worker says so before the log has the hole): output what is held
    /// back and a lost marker, and continue at `end`.
    pub async fn skip_lost(&mut self, path: &Path, end: u64, out: &mut Vec<u8>) -> Result<()> {
        if self.done || end <= self.read_pos {
            return Ok(());
        }
        self.release(path, out).await?;
        out.extend_from_slice(&lost_marker(end - self.read_pos));
        self.filter.restart(end, false);
        self.read_pos = end;
        self.ahead_of_log = true;
        self.line_start_unknown = false;
        Ok(())
    }

    /// Output what is held back, unchanged: the unsafe tail and an unfinished
    /// last line. For a session that has finished, whose log is complete.
    async fn release(&mut self, path: &Path, out: &mut Vec<u8>) -> Result<()> {
        // The `--until` LF was searched for in the carry when it was read.
        let carry = std::mem::take(&mut self.carry);
        self.carry_esc = None;
        self.filter.feed(&carry, out);
        let end = self.filter.pos;
        if let Some(start) = self.filter.release(out) {
            // A replaced line that never got its LF: its bytes were counted,
            // not kept, so read them again.
            let mut f = tokio::fs::File::open(path).await?;
            f.seek(std::io::SeekFrom::Start(start)).await?;
            (&mut f).take(end - start).read_to_end(out).await?;
        }
        Ok(())
    }
}

/// Read `[since, end)` of the log once: to the `--until` end, or to the
/// current EOF minus a held-back tail (nothing is held back once the session
/// had `finished`). Returns the output and the raw offset just after what it
/// accounts for.
pub async fn read_range(
    path: &Path,
    since: u64,
    until: Option<u64>,
    opts: LineOptions,
    finished: bool,
) -> Result<(Vec<u8>, u64)> {
    let mut reader = RangeReader::open(path, since, until, opts).await?;
    let mut out = Vec::new();
    reader.pump(path, usize::MAX, finished, &mut out).await?;
    Ok((out, reader.offset()))
}

/// `--last-kept BYTES`: the latest line start `S` in `[since, until)` such
/// that the lines in `[S, end)` that the `--until` read keeps (not replaced by
/// a `--skip-json` marker, not held back) hold at least `target` bytes, where
/// `end` is the end of the `--until` range (just after the first LF at index
/// `>= until - 1`, or the end of the log). If they never do, the first line
/// start at or after `since`. Returns `since` if no line starts in
/// `(since, until)`, and for a degenerate range (`until <= since`, or `since`
/// at or past the end of the log). The scan never goes back into a lost
/// range ([`read_gaps`]): `since` is raised to the end of the last one
/// before `until`.
///
/// The log is scanned backwards from `until` in [`CHUNK`]-sized reads; each
/// line is judged from its head as [`LineFilter`] would. Only the line that
/// holds byte `until - 1` is read forwards, to find its end, and only when
/// its length counts. Nothing but the current chunk and a line head is held
/// in memory. `finished` tells that the session had finished: an unfinished
/// last line then counts as output unchanged, as a range read releases it.
pub async fn last_kept_start(
    path: &Path,
    since: u64,
    until: u64,
    rules: &[SkipRule],
    target: u64,
    finished: bool,
) -> Result<u64> {
    let path = path.to_path_buf();
    let rules = rules.to_vec();
    tokio::task::spawn_blocking(move || {
        let mut f = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(since),
            Err(e) => return Err(e.into()),
        };
        let len = f.metadata()?.len();
        // Never scan back into a lost range (a hole): the lines before it
        // count as not reached.
        let since = read_gaps(&path)?
            .iter()
            .filter(|(start, _)| *start < until)
            .fold(since, |lo, &(_, end)| lo.max(end.min(until)));
        if since >= until {
            return Ok(since);
        }
        let mut scan = BackScan {
            rules: &rules,
            target,
            total: 0,
            next_start: None,
            lowest: None,
        };
        Ok(scan
            .run(&mut f, len, since, until, finished)?
            .unwrap_or(since))
    })
    .await?
}

/// `log --last-kept target --until until --skip-json ...`: the `--until` read
/// from [`last_kept_start`] `S` with `--skip-partial`, preceded, when `S` is
/// after `since`, by one marker for `[since, S)`. Offsets stay exact for a
/// reader that starts at `since`. Returns the output and the raw offset just
/// after what it accounts for, as [`read_range`].
pub async fn read_last_kept(
    path: &Path,
    since: u64,
    until: u64,
    skip_json: Vec<SkipRule>,
    target: u64,
    finished: bool,
) -> Result<(Vec<u8>, u64)> {
    let start = last_kept_start(path, since, until, &skip_json, target, finished).await?;
    let opts = LineOptions {
        skip_json,
        skip_partial: true,
    };
    let (rest, offset) = read_range(path, start, Some(until), opts, finished).await?;
    if start <= since {
        return Ok((rest, offset));
    }
    let mut out = marker(start - since);
    out.extend_from_slice(&rest);
    Ok((out, offset))
}

/// State of the [`last_kept_start`] scan: line starts are visited from the
/// highest down.
struct BackScan<'a> {
    rules: &'a [SkipRule],
    target: u64,
    /// Kept bytes of the lines visited so far.
    total: u64,
    /// Start of the line above the current one, i.e. the current line's end.
    next_start: Option<u64>,
    /// The lowest line start visited so far.
    lowest: Option<u64>,
}

impl BackScan<'_> {
    /// The start found, or `None` if no line starts in `[since, until)`.
    fn run(
        &mut self,
        f: &mut std::fs::File,
        len: u64,
        since: u64,
        until: u64,
        finished: bool,
    ) -> std::io::Result<Option<u64>> {
        let u = until.min(len);
        if u <= since {
            return Ok(None);
        }
        // Line starts `p` in [since, u) are 0 (if since is 0) and the bytes
        // after the LFs at [since - 1, u - 1). Scan those LFs backwards.
        let lo = since.saturating_sub(1);
        let mut hi = u - 1;
        // Up to HEAD_LIMIT bytes of the log from `hi`: the rest of a head
        // that starts near the end of the current chunk.
        let mut upper = read_at(f, hi, (HEAD_LIMIT as u64).min(len - hi) as usize)?;
        let mut chunk = vec![0u8; CHUNK];
        while hi > lo {
            let start = hi.saturating_sub(CHUNK as u64).max(lo);
            let n = (hi - start) as usize;
            read_exact_at(f, start, &mut chunk[..n])?;
            let mut i = n;
            while let Some(q) = chunk[..i].iter().rposition(|&b| b == b'\n') {
                i = q;
                let p = start + q as u64 + 1;
                let reached = match self.next_start {
                    None => self.visit_last(f, len, p, u, finished)?,
                    Some(end) => {
                        let want = (HEAD_LIMIT as u64).min(end - p) as usize;
                        let off = q + 1;
                        let head: std::borrow::Cow<[u8]> = if off + want <= n {
                            chunk[off..off + want].into()
                        } else {
                            let mut v = chunk[off..n].to_vec();
                            v.extend_from_slice(&upper[..want - (n - off)]);
                            v.into()
                        };
                        self.visit(p, end, &head)
                    }
                };
                if reached {
                    return Ok(Some(p));
                }
            }
            let mut next = chunk[..n.min(HEAD_LIMIT)].to_vec();
            if next.len() < HEAD_LIMIT {
                next.extend_from_slice(&upper[..upper.len().min(HEAD_LIMIT - next.len())]);
            }
            upper = next;
            hi = start;
        }
        if since == 0 {
            // Offset 0 is a line start without an LF before it.
            let reached = match self.next_start {
                None => self.visit_last(f, len, 0, u, finished)?,
                Some(end) => {
                    let want = (HEAD_LIMIT as u64).min(end) as usize;
                    self.visit(0, end, &upper[..want])
                }
            };
            if reached {
                return Ok(Some(0));
            }
        }
        Ok(self.lowest)
    }

    /// Count the complete line `[p, end)` with the given head; true once the
    /// target is reached.
    fn visit(&mut self, p: u64, end: u64, head: &[u8]) -> bool {
        if self.rules.is_empty() || scan_head(self.rules, head) != Head::Match {
            self.total += end - p;
        }
        self.next_start = Some(p);
        self.lowest = Some(p);
        self.total >= self.target
    }

    /// Count the line that starts at `p` and holds byte `u - 1`: the last
    /// line of the range, which may be unfinished.
    fn visit_last(
        &mut self,
        f: &mut std::fs::File,
        len: u64,
        p: u64,
        u: u64,
        finished: bool,
    ) -> std::io::Result<bool> {
        let head = read_at(f, p, (HEAD_LIMIT as u64).min(len - p) as usize)?;
        let decided = if self.rules.is_empty() {
            Head::NoMatch
        } else {
            scan_head(self.rules, &head)
        };
        // Its LF is at or after `u - 1`; `None` = no LF yet.
        let lf = |f: &mut std::fs::File| first_lf_from(f, (u - 1).max(p), len);
        let kept = match decided {
            // A replaced line counts nothing.
            Head::Match if head.contains(&b'\n') => 0,
            // A line that could be replaced but has no LF yet is held back.
            Head::Match | Head::Undecided if !finished => 0,
            // Once the session has finished, such a line is output unchanged.
            Head::Match => match lf(f)? {
                Some(_) => 0,
                None => len - p,
            },
            Head::NoMatch | Head::Undecided => match lf(f)? {
                Some(lf) => lf + 1 - p,
                None => len - p,
            },
        };
        self.total += kept;
        self.next_start = Some(p);
        self.lowest = Some(p);
        Ok(self.total >= self.target)
    }
}

/// Up to `n` bytes of the log at `at` (fewer at its end).
fn read_at(f: &mut std::fs::File, at: u64, n: usize) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek};
    f.seek(std::io::SeekFrom::Start(at))?;
    let mut buf = Vec::with_capacity(n);
    f.take(n as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

fn read_exact_at(f: &mut std::fs::File, at: u64, buf: &mut [u8]) -> std::io::Result<()> {
    use std::io::{Read, Seek};
    f.seek(std::io::SeekFrom::Start(at))?;
    f.read_exact(buf)
}

/// Offset of the first LF in `[from, len)`, read in chunks that are not kept.
fn first_lf_from(f: &mut std::fs::File, from: u64, len: u64) -> std::io::Result<Option<u64>> {
    let mut pos = from;
    let mut buf = vec![0u8; CHUNK];
    while pos < len {
        let n = (CHUNK as u64).min(len - pos) as usize;
        read_exact_at(f, pos, &mut buf[..n])?;
        if let Some(i) = buf[..n].iter().position(|&b| b == b'\n') {
            return Ok(Some(pos + i as u64));
        }
        pos += n as u64;
    }
    Ok(None)
}

/// True if raw offset `at` is a line start: 0, or just after an LF.
async fn at_line_start(path: &Path, at: u64) -> Result<bool> {
    Ok(at == 0 || last_lf_before(path, at, at - 1).await?.is_some())
}

/// Offset of the last LF in `[lo, before)`, scanning backwards from `before`.
async fn last_lf_before(path: &Path, before: u64, lo: u64) -> Result<Option<u64>> {
    let mut f = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let len = f.metadata().await?.len();
    let mut hi = before.min(len);
    let mut buf = vec![0u8; CHUNK.min(64 * 1024)];
    while hi > lo {
        let start = hi.saturating_sub(buf.len() as u64).max(lo);
        let n = (hi - start) as usize;
        f.seek(std::io::SeekFrom::Start(start)).await?;
        f.read_exact(&mut buf[..n]).await?;
        if let Some(i) = buf[..n].iter().rposition(|&b| b == b'\n') {
            return Ok(Some(start + i as u64));
        }
        hi = start;
    }
    Ok(None)
}

/// How many leading bytes of `bytes` are safe to emit right now. Holds back a
/// trailing unterminated ANSI escape and a trailing truncated UTF-8 char so an
/// incremental reader never splits one. Genuinely invalid bytes are NOT held
/// back (they'd never complete).
pub fn safe_prefix_len(bytes: &[u8]) -> usize {
    split_tail(bytes).0
}

/// [`safe_prefix_len`], plus the index of the ESC of a held-back unterminated
/// escape run (the last ESC in `bytes`).
fn split_tail(bytes: &[u8]) -> (usize, Option<usize>) {
    // 1) Unterminated ANSI escape: if the run from the last ESC has no
    //    terminator yet, cut before it.
    let held_esc = bytes
        .iter()
        .rposition(|&b| b == 0x1b)
        .filter(|&esc| !escape_complete(&bytes[esc..]));
    // 2) Truncated trailing UTF-8 char before that.
    (
        utf8_safe_end(bytes, held_esc.unwrap_or(bytes.len())),
        held_esc,
    )
}

/// `end`, or the start of a truncated UTF-8 char that `bytes[..end]` ends
/// with: the last non-continuation byte among the final four, if the sequence
/// it starts is a valid but incomplete prefix.
fn utf8_safe_end(bytes: &[u8], end: usize) -> usize {
    let tail_start = end.saturating_sub(4);
    if let Some(lead) = (tail_start..end).rev().find(|&i| bytes[i] & 0xc0 != 0x80)
        && let Err(e) = std::str::from_utf8(&bytes[lead..end])
        && e.valid_up_to() == 0
        && e.error_len().is_none()
    {
        return lead;
    }
    end
}

/// True if the ANSI escape run starting at `tail[0] == ESC (0x1b)` already
/// carries its terminator. Conservative: unknown/short forms are treated as
/// complete so a reader never stalls on output it can't classify.
fn escape_complete(tail: &[u8]) -> bool {
    match tail.get(1) {
        None => false, // lone trailing ESC — more is coming
        Some(&kind) => escape_terminated(kind, &tail[2..]),
    }
}

/// True if `rest`, the bytes after `ESC kind`, carry the terminator of an
/// escape run of that kind. For a run already known to be unterminated whose
/// bytes after `ESC kind` hold no ESC, this also tells whether appending
/// `rest` terminates it.
///
/// A string run (OSC, DCS, SOS, PM, APC) ends at its ST `ESC \` or, as in a
/// terminal's parser, at any later ESC. [`split_tail`] judges only the run
/// from the last ESC, so on that path `rest` never holds an ESC: an ST shows
/// up as a new, complete two-byte run `ESC \` that releases the string before
/// it. The ST check below serves direct callers that pass a whole run.
fn escape_terminated(kind: u8, rest: &[u8]) -> bool {
    let st = || rest.windows(2).any(|w| w == [0x1b, b'\\']);
    // CAN and SUB abort any escape run, as in a terminal's parser.
    let cancelled = || rest.iter().any(|&b| b == 0x18 || b == 0x1a);
    match kind {
        // CSI `ESC [ … final`: final byte is 0x40..=0x7e.
        b'[' => rest.iter().any(|&b| (0x40..=0x7e).contains(&b)) || cancelled(),
        // OSC `ESC ] … (BEL | ST)`: terminated by 0x07 or `ESC \`.
        b']' => rest.contains(&0x07) || st() || cancelled(),
        // DCS `ESC P`, SOS `ESC X`, PM `ESC ^` and APC `ESC _` (sixel, tmux
        // passthrough, kitty graphics): strings terminated only by ST.
        b'P' | b'X' | b'^' | b'_' => st() || cancelled(),
        // SS3 `ESC O <byte>` (e.g. F1–F4): needs the trailing byte.
        b'O' => !rest.is_empty(),
        // nF `ESC <intermediates 0x20..=0x2f> <final>`, such as the charset
        // designation `ESC ( B` that `tput sgr0` emits: more intermediates
        // may follow, and the run ends at a final byte in 0x30..=0x7e. Other
        // bytes before it (controls, DEL, bytes above 0x7f) do not end it.
        0x20..=0x2f => rest.iter().any(|&b| (0x30..=0x7e).contains(&b)) || cancelled(),
        // Two-byte `ESC <byte>`: already complete.
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(flags: &[&str]) -> Vec<SkipRule> {
        flags.iter().map(|f| f.parse().unwrap()).collect()
    }

    fn agent() -> Vec<SkipRule> {
        rules(&["type=agent_end", "type=response,command=get_messages"])
    }

    /// Feed `input` in pieces of `step` bytes; return output and committed.
    fn run(
        rules: Vec<SkipRule>,
        start: u64,
        line_start: bool,
        input: &[u8],
        step: usize,
    ) -> (Vec<u8>, u64) {
        let mut f = LineFilter::new(rules.into(), start, line_start);
        let mut out = Vec::new();
        for piece in input.chunks(step.max(1)) {
            f.feed(piece, &mut out);
        }
        (out, f.committed())
    }

    #[test]
    fn parses_rules() {
        let r: SkipRule = "type=response,command=get_messages".parse().unwrap();
        assert_eq!(r.pairs.len(), 2);
        assert!("type".parse::<SkipRule>().is_err());
        assert!("=x".parse::<SkipRule>().is_err());
        assert!("k=".parse::<SkipRule>().is_ok());
    }

    #[test]
    fn marker_format_and_length() {
        assert_eq!(marker(42), b"\x1b_babysit-skip:42\x1b\\\n");
        assert_eq!(
            marker(1234567).len(),
            "\x1b_babysit-skip:1234567\x1b\\\n".len()
        );
    }

    #[test]
    fn head_scanner_matches_leading_string_members() {
        let r = agent();
        assert_eq!(
            scan_head(&r, br#"{"type":"agent_end","messages":[1]}"#),
            Head::Match
        );
        assert_eq!(
            scan_head(&r, b"  \t{ \"type\" : \"agent_end\" }\n"),
            Head::Match
        );
        assert_eq!(
            scan_head(&r, br#"{"id":"x","type":"response","command":"get_messages","success":true,"data":{}}"#),
            Head::Match
        );
        // Numbers, booleans and null are skipped over.
        assert_eq!(
            scan_head(
                &r,
                b"{\"n\":-1.5e3,\"b\":false,\"z\":null,\"t\":true,\"type\":\"agent_end\"}\n"
            ),
            Head::Match
        );
        // One rule must match completely.
        assert_eq!(
            scan_head(&r, b"{\"type\":\"response\",\"command\":\"prompt\"}\n"),
            Head::NoMatch
        );
        assert_eq!(
            scan_head(&r, b"{\"command\":\"get_messages\"}\n"),
            Head::NoMatch
        );
        // Exact value, not a prefix.
        assert_eq!(scan_head(&r, b"{\"type\":\"agent_end2\"}\n"), Head::NoMatch);
    }

    #[test]
    fn head_scanner_stops_at_nested_values_and_junk() {
        let r = agent();
        // An object value that ends returns to the members after it.
        assert_eq!(
            scan_head(&r, b"{\"data\":{},\"type\":\"agent_end\"}\n"),
            Head::Match
        );
        // After an array value nothing more is read.
        assert_eq!(
            scan_head(&r, b"{\"data\":[],\"type\":\"agent_end\"}\n"),
            Head::NoMatch
        );
        assert_eq!(
            scan_head(&r, b"{\"x\":nope,\"type\":\"agent_end\"}\n"),
            Head::NoMatch
        );
        // Escaped strings are skipped over and never recorded.
        assert_eq!(
            scan_head(&r, b"{\"type\":\"agent\\u005fend\"}\n"),
            Head::NoMatch
        );
        assert_eq!(
            scan_head(&r, b"{\"s\":\"a\\\"b\",\"type\":\"agent_end\"}\n"),
            Head::Match
        );
        // Not an object, empty, plain text.
        assert_eq!(scan_head(&r, b"[\"type\",\"agent_end\"]\n"), Head::NoMatch);
        assert_eq!(scan_head(&r, b"\n"), Head::NoMatch);
        assert_eq!(scan_head(&r, b"hello\n"), Head::NoMatch);
        assert_eq!(scan_head(&r, b"{}\n"), Head::NoMatch);
        // A CR before the LF is just part of the line.
        assert_eq!(scan_head(&r, b"{\"type\":\"agent_end\"}\r\n"), Head::Match);
    }

    #[test]
    fn head_scanner_partial_lines() {
        let r = agent();
        assert_eq!(scan_head(&r, b""), Head::Undecided);
        assert_eq!(scan_head(&r, b"  "), Head::Undecided);
        assert_eq!(scan_head(&r, b"{\"ty"), Head::Undecided);
        assert_eq!(scan_head(&r, b"{\"type\":\"agent_e"), Head::Undecided);
        assert_eq!(scan_head(&r, b"{\"n\":12"), Head::Undecided);
        assert_eq!(scan_head(&r, b"{\"b\":tr"), Head::Undecided);
        assert_eq!(scan_head(&r, b"{\"type\":\"response\""), Head::Undecided);
        // Already decided either way.
        assert_eq!(scan_head(&r, b"{\"type\":\"agent_end\""), Head::Match);
        assert_eq!(
            scan_head(&r, b"{\"type\":\"agent_end\",\"messages\":[{"),
            Head::Match
        );
        // A nested object being read may still hold matching members.
        assert_eq!(
            scan_head(&r, b"{\"type\":\"message\",\"data\":{"),
            Head::Undecided
        );
        assert_eq!(
            scan_head(&r, b"{\"type\":\"message\",\"data\":["),
            Head::NoMatch
        );
        assert_eq!(scan_head(&r, b"plain text"), Head::NoMatch);
        assert_eq!(scan_head(&r, b"{\"b\":tx"), Head::NoMatch);
    }

    #[test]
    fn head_scanner_descends_into_nested_objects() {
        let r = rules(&["type=message_start,message.role=toolResult"]);
        let line = br#"{"type":"message_start","message":{"role":"toolResult","toolCallId":"x","content":[{"type":"text"}]}}"#;
        assert_eq!(scan_head(&r, line), Head::Match);
        // Decided as soon as the nested member is read.
        assert_eq!(
            scan_head(&r, &line[..line.iter().position(|&b| b == b'x').unwrap()]),
            Head::Match
        );
        assert_eq!(
            scan_head(&r, br#"{"type":"message_start","message":{"role":"user"}}"#),
            Head::NoMatch
        );
        // Every K=V of the rule must match; a key not seen does not.
        assert_eq!(
            scan_head(&r, br#"{"message":{"role":"toolResult"}}"#),
            Head::NoMatch
        );
        assert_eq!(
            scan_head(&r, br#"{"type":"message_start","role":"toolResult"}"#),
            Head::NoMatch
        );
        // The path is the full chain of keys, recursively.
        let deep = rules(&["a.b.c=v"]);
        assert_eq!(scan_head(&deep, br#"{"a":{"b":{"c":"v"}}}"#), Head::Match);
        assert_eq!(scan_head(&deep, br#"{"a":{"c":"v"}}"#), Head::NoMatch);
        assert_eq!(scan_head(&deep, br#"{"b":{"c":"v"}}"#), Head::NoMatch);
        assert_eq!(
            scan_head(&deep, br#"{"a":{"b":{"c":"v2"}}}"#),
            Head::NoMatch
        );
        // A nested member is not a top-level one.
        assert_eq!(
            scan_head(
                &rules(&["role=toolResult"]),
                br#"{"message":{"role":"toolResult"}}"#
            ),
            Head::NoMatch
        );
    }

    #[test]
    fn head_scanner_continues_after_a_nested_object_ends() {
        let r = rules(&["type=message_start,message.role=toolResult"]);
        // Members after a nested object (with nested objects of its own) are
        // the parent's again.
        assert_eq!(
            scan_head(
                &r,
                br#"{"message":{"meta":{"n":1,"x":{}},"role":"toolResult"},"type":"message_start"}"#
            ),
            Head::Match
        );
        // A member after the nested object is not under its path.
        assert_eq!(
            scan_head(
                &r,
                br#"{"type":"message_start","message":{"x":"y"},"role":"toolResult"}"#
            ),
            Head::NoMatch
        );
        let r = rules(&["a.b=1,c=2"]);
        assert_eq!(
            scan_head(&r, b"{ \"a\" : { \"b\" : \"1\" } , \"c\" : \"2\" }\n"),
            Head::Match
        );
    }

    #[test]
    fn head_scanner_stops_at_arrays_and_junk_at_any_level() {
        let r = rules(&["type=message_start,message.role=toolResult"]);
        // An array, in the nested object or before it, ends the scan.
        assert_eq!(
            scan_head(
                &r,
                br#"{"type":"message_start","message":{"content":[],"role":"toolResult"}}"#
            ),
            Head::NoMatch
        );
        assert_eq!(
            scan_head(
                &r,
                br#"{"type":"message_start","a":[],"message":{"role":"toolResult"}}"#
            ),
            Head::NoMatch
        );
        // So does junk inside the nested object, also for the parent.
        assert_eq!(
            scan_head(&r, br#"{"message":{"n":nope},"type":"message_start"}"#),
            Head::NoMatch
        );
        assert_eq!(
            scan_head(&rules(&["type=x"]), br#"{"m":{"a":1 "b":2},"type":"x"}"#),
            Head::NoMatch
        );
    }

    #[test]
    fn head_scanner_nested_escapes_and_head_limit() {
        let r = rules(&["type=message_start,message.role=toolResult"]);
        // An escaped key on the path records nothing below it; escaped
        // values are never recorded; the scan goes on after them.
        assert_eq!(
            scan_head(
                &r,
                br#"{"type":"message_start","mess\u0061ge":{"role":"toolResult"}}"#
            ),
            Head::NoMatch
        );
        assert_eq!(
            scan_head(
                &r,
                br#"{"type":"message_start","message":{"role":"tool\u0052esult"}}"#
            ),
            Head::NoMatch
        );
        assert_eq!(
            scan_head(
                &r,
                br#"{"x":{"k\"":{"role":"a"},"s":"a\"b"},"type":"message_start","message":{"role":"toolResult"}}"#
            ),
            Head::Match
        );
        // Nested members past the first KiB do not count.
        let pad = "x".repeat(HEAD_LIMIT);
        let late = format!(
            "{{\"type\":\"message_start\",\"message\":{{\"pad\":\"{pad}\",\"role\":\"toolResult\"}}}}\n"
        );
        assert_eq!(scan_head(&r, late.as_bytes()), Head::NoMatch);
        assert_eq!(scan_head(&r, &late.as_bytes()[..HEAD_LIMIT]), Head::NoMatch);
        // Within it, an unfinished nested object is undecided.
        assert_eq!(
            scan_head(&r, &late.as_bytes()[..HEAD_LIMIT - 1]),
            Head::Undecided
        );
        let early = format!(
            "{{\"type\":\"message_start\",\"message\":{{\"role\":\"toolResult\",\"pad\":\"{pad}\"}}}}\n"
        );
        assert_eq!(scan_head(&r, early.as_bytes()), Head::Match);
    }

    #[test]
    fn head_scanner_reads_only_the_first_kib() {
        let r = agent();
        let pad = "x".repeat(HEAD_LIMIT);
        let late = format!("{{\"pad\":\"{pad}\",\"type\":\"agent_end\"}}\n");
        assert_eq!(scan_head(&r, late.as_bytes()), Head::NoMatch);
        // Incomplete but already HEAD_LIMIT long: decided.
        assert_eq!(scan_head(&r, &late.as_bytes()[..HEAD_LIMIT]), Head::NoMatch);
        let early = format!("{{\"type\":\"agent_end\",\"pad\":\"{pad}\"}}\n");
        assert_eq!(scan_head(&r, early.as_bytes()), Head::Match);
        // A member that straddles the limit does not count.
        let fill = "y".repeat(HEAD_LIMIT - 20);
        let straddle = format!("{{\"p\":\"{fill}\",\"type\":\"agent_end\"}}\n");
        assert!(straddle.find("agent_end").unwrap() + 10 > HEAD_LIMIT);
        assert_eq!(scan_head(&r, straddle.as_bytes()), Head::NoMatch);
    }

    #[test]
    fn filter_replaces_matching_lines_at_any_chunking() {
        let big = format!(
            "{{\"type\":\"agent_end\",\"messages\":[\"{}\"]}}\n",
            "m".repeat(5000)
        );
        let keep1 = "{\"type\":\"message_update\",\"x\":1}\n";
        let resp = "{\"id\":\"x\",\"type\":\"response\",\"command\":\"get_messages\",\"success\":true,\"data\":{}}\r\n";
        let keep2 = "plain line\n";
        let input = format!("{keep1}{big}{resp}{keep2}");
        let mut expected = keep1.as_bytes().to_vec();
        expected.extend(marker(big.len() as u64));
        expected.extend(marker(resp.len() as u64));
        expected.extend(keep2.as_bytes());
        for step in [1, 2, 3, 7, 64, 1023, 1024, 1025, 4096, input.len()] {
            let (out, committed) = run(agent(), 0, true, input.as_bytes(), step);
            assert_eq!(out, expected, "step {step}");
            assert_eq!(committed, input.len() as u64);
        }
    }

    #[test]
    fn filter_without_rules_passes_everything() {
        let input = b"{\"type\":\"agent_end\"}\npartial";
        let (out, committed) = run(Vec::new(), 10, true, input, 3);
        assert_eq!(out, input);
        assert_eq!(committed, 10 + input.len() as u64);
    }

    #[test]
    fn filter_passes_first_partial_line_when_start_unknown() {
        let input = b"\"agent_end\"}\n{\"type\":\"agent_end\"}\n";
        let (out, committed) = run(agent(), 100, false, input, 5);
        let mut expected = b"\"agent_end\"}\n".to_vec();
        expected.extend(marker(21));
        assert_eq!(out, expected);
        assert_eq!(committed, 100 + input.len() as u64);
        // A partial line that looks like a matching line is not judged.
        let input = b"{\"type\":\"agent_end\"}\n";
        let (out, _) = run(agent(), 7, false, input, 4);
        assert_eq!(out, input);
    }

    #[test]
    fn filter_holds_back_undecided_and_matching_tails() {
        let done = "{\"a\":\"b\"}\n";
        // Undecided head: held back.
        let input = format!("{done}{{\"type\":\"agen");
        let (out, committed) = run(agent(), 0, true, input.as_bytes(), 4);
        assert_eq!(out, done.as_bytes());
        assert_eq!(committed, done.len() as u64);
        // Matching but without its LF: held back.
        let input = format!("{done}{{\"type\":\"agent_end\",\"messages\":[1,2");
        let (out, committed) = run(agent(), 0, true, input.as_bytes(), 4);
        assert_eq!(out, done.as_bytes());
        assert_eq!(committed, done.len() as u64);
        // Decided not to match: emitted as it arrives.
        let input = format!("{done}{{\"type\":\"message\",\"x\":[1,2");
        let (out, committed) = run(agent(), 0, true, input.as_bytes(), 4);
        assert_eq!(out, input.as_bytes());
        assert_eq!(committed, input.len() as u64);
    }

    #[test]
    fn filter_continues_across_feeds_like_follow() {
        let mut f = LineFilter::new(agent().into(), 0, true);
        let mut out = Vec::new();
        f.feed(b"{\"type\":\"agent_end\",", &mut out);
        assert!(out.is_empty());
        assert_eq!(f.committed(), 0);
        f.feed(b"\"messages\":[]}", &mut out);
        assert!(out.is_empty());
        f.feed(b"\nok\n", &mut out);
        let mut expected = marker(35);
        expected.extend(b"ok\n");
        assert_eq!(out, expected);
        assert_eq!(f.committed(), 38);
    }

    #[test]
    fn safe_prefix_holds_back_truncated_utf8() {
        // "héllo" where é (0xc3 0xa9) is split after the lead byte.
        let full = "héllo".as_bytes();
        let bytes = &full[..2];
        assert_eq!(safe_prefix_len(bytes), 1);
        let euro = "a€".as_bytes();
        assert_eq!(safe_prefix_len(&euro[..3]), 1);
        assert_eq!(safe_prefix_len(euro), euro.len());
        // Also after earlier invalid bytes.
        assert_eq!(safe_prefix_len(b"\xffab\xe2\x82"), 3);
    }

    #[test]
    fn safe_prefix_keeps_complete_utf8() {
        let bytes = "héllo".as_bytes();
        assert_eq!(safe_prefix_len(bytes), bytes.len());
    }

    #[test]
    fn safe_prefix_passes_invalid_bytes_through() {
        // A genuinely invalid byte (0xff) is NOT held back — it would never
        // complete.
        assert_eq!(safe_prefix_len(b"ab\xffcd"), 5);
        assert_eq!(safe_prefix_len(b"ab\xff"), 3);
        assert_eq!(safe_prefix_len(b"ab\xf0\x82"), 4);
    }

    #[test]
    fn safe_prefix_holds_back_partial_ansi() {
        // CSI without its final byte must be held back.
        let bytes = b"hi\x1b[31";
        assert_eq!(safe_prefix_len(bytes), 2);
        // Once the final byte arrives, the whole run is safe.
        let done = b"hi\x1b[31m";
        assert_eq!(safe_prefix_len(done), done.len());
    }

    #[test]
    fn escape_complete_classifies_common_forms() {
        assert!(!escape_complete(b"\x1b")); // lone ESC
        assert!(!escape_complete(b"\x1b[31")); // CSI, no final
        assert!(escape_complete(b"\x1b[31m"));
        assert!(!escape_complete(b"\x1b]0;title")); // OSC, no terminator
        assert!(escape_complete(b"\x1b]0;title\x07"));
        assert!(escape_complete(b"\x1b]0;title\x1b\\"));
        assert!(!escape_complete(b"\x1bO"));
        assert!(escape_complete(b"\x1bOP"));
        assert!(escape_complete(b"\x1b=")); // two-byte form
        // nF: intermediates, then a final byte.
        assert!(!escape_complete(b"\x1b("));
        assert!(!escape_complete(b"\x1b$("));
        assert!(!escape_complete(b"\x1b( \n\x7f\x80"));
        assert!(escape_complete(b"\x1b(B"));
        assert!(escape_complete(b"\x1b)0"));
        assert!(escape_complete(b"\x1b$(B"));
        assert!(escape_complete(b"\x1b#8"));
        assert!(escape_complete(b"\x1b(\x18"));
        // The skip marker itself is a complete APC-style run.
        assert!(escape_complete(&marker(5)));
        // DCS, SOS, PM and APC strings end only at ST (not at BEL).
        for kind in *b"PX^_" {
            assert!(!escape_complete(&[0x1b, kind, b'q', b'#', 0x07]));
            assert!(escape_complete(&[0x1b, kind, b'q', 0x1b, b'\\']));
        }
        // CAN and SUB abort a run.
        assert!(escape_complete(b"\x1b]0;ti\x18tle"));
        assert!(escape_complete(b"\x1bPq\x1a"));
        assert!(escape_complete(b"\x1b[3\x18"));
    }

    #[test]
    fn safe_prefix_holds_back_string_escapes() {
        assert_eq!(safe_prefix_len(b"a\x1bPq#0;2;0;0;0"), 1);
        assert_eq!(safe_prefix_len(b"a\x1b_Gf=100;AAAA"), 1);
        let done = b"a\x1b_Gf=100;AAAA\x1b\\b";
        assert_eq!(safe_prefix_len(done), done.len());
        // A trailing lone ESC that may start the ST is held back (the
        // string before it is not: a lone ESC is the last escape run).
        assert_eq!(safe_prefix_len(b"a\x1b_Gf=100;AAAA\x1b"), 14);
    }

    struct TempLog(std::path::PathBuf);

    impl TempLog {
        fn new(label: &str, bytes: &[u8]) -> Self {
            let path = std::env::temp_dir().join(format!(
                "babysit-rawlog-{label}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::write(&path, bytes).unwrap();
            TempLog(path)
        }
    }

    impl Drop for TempLog {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(gaps_path(&self.0));
        }
    }

    async fn until(log: &TempLog, since: u64, until: u64) -> (String, u64) {
        let (out, off) = read_range(&log.0, since, Some(until), LineOptions::default(), false)
            .await
            .unwrap();
        (String::from_utf8(out).unwrap(), off)
    }

    #[tokio::test]
    async fn until_boundaries() {
        // Lines: "aaa\n" [0,4), "bb\n" [4,7), "cccc\n" [7,12), "dd" [12,14).
        let log = TempLog::new("until", b"aaa\nbb\ncccc\ndd");
        assert_eq!(until(&log, 0, 0).await, (String::new(), 0));
        assert_eq!(until(&log, 0, 1).await, ("aaa\n".into(), 4));
        assert_eq!(until(&log, 0, 3).await, ("aaa\n".into(), 4));
        // Until exactly after a LF: that line is the last one.
        assert_eq!(until(&log, 0, 4).await, ("aaa\n".into(), 4));
        assert_eq!(until(&log, 0, 5).await, ("aaa\nbb\n".into(), 7));
        assert_eq!(until(&log, 0, 7).await, ("aaa\nbb\n".into(), 7));
        assert_eq!(until(&log, 0, 8).await, ("aaa\nbb\ncccc\n".into(), 12));
        // No LF at or after until - 1: to EOF.
        assert_eq!(until(&log, 0, 13).await, ("aaa\nbb\ncccc\ndd".into(), 14));
        assert_eq!(until(&log, 0, 1000).await, ("aaa\nbb\ncccc\ndd".into(), 14));
        // From a line start and from inside a line.
        assert_eq!(until(&log, 4, 8).await, ("bb\ncccc\n".into(), 12));
        assert_eq!(until(&log, 5, 6).await, ("b\n".into(), 7));
        // Until at or before since: empty if the range already ended, else
        // the line holding until - 1 is completed.
        assert_eq!(until(&log, 4, 4).await, (String::new(), 4));
        assert_eq!(until(&log, 5, 5).await, ("b\n".into(), 7));
        assert_eq!(until(&log, 9, 8).await, ("cc\n".into(), 12));
        assert_eq!(until(&log, 9, 2).await, (String::new(), 9));
        assert_eq!(until(&log, 14, 20).await, (String::new(), 14));
    }

    #[tokio::test]
    async fn until_stops_reading_across_chunks() {
        let mut bytes = vec![b'x'; CHUNK + 10];
        bytes[CHUNK + 4] = b'\n';
        bytes.extend(vec![b'y'; CHUNK * 3]);
        let log = TempLog::new("chunks", &bytes);
        let (out, off) = read_range(&log.0, 0, Some(100), LineOptions::default(), false)
            .await
            .unwrap();
        assert_eq!(out.len(), CHUNK + 5);
        assert_eq!(off, CHUNK as u64 + 5);
        // The LF is the last byte of the first chunk.
        let mut bytes = vec![b'x'; CHUNK * 2];
        bytes[CHUNK - 1] = b'\n';
        let log = TempLog::new("edge", &bytes);
        let (out, off) = read_range(&log.0, 0, Some(CHUNK as u64), LineOptions::default(), false)
            .await
            .unwrap();
        assert_eq!((out.len(), off), (CHUNK, CHUNK as u64));
    }

    #[tokio::test]
    async fn range_with_skip_rules() {
        let big = format!(
            "{{\"type\":\"agent_end\",\"m\":\"{}\"}}\n",
            "z".repeat(CHUNK + 3)
        );
        let a = "{\"type\":\"turn_start\"}\n";
        let tail = "{\"type\":\"agent_end\",\"m\":\"unfinished";
        let input = format!("{a}{big}{a}{tail}");
        let log = TempLog::new("skip", input.as_bytes());
        let mut expected = a.as_bytes().to_vec();
        expected.extend(marker(big.len() as u64));
        expected.extend(a.as_bytes());
        // Whole read: the matching unfinished tail is held back.
        let (out, off) = read_range(&log.0, 0, None, agent().into(), false)
            .await
            .unwrap();
        assert_eq!(out, expected);
        assert_eq!(off, (input.len() - tail.len()) as u64);
        // Since at a line start: the big line is judged.
        let (out, off) = read_range(&log.0, a.len() as u64, None, agent().into(), false)
            .await
            .unwrap();
        assert_eq!(out, expected[a.len()..]);
        assert_eq!(off, (input.len() - tail.len()) as u64);
        // Since inside the big line: its rest passes unchanged.
        let since = a.len() as u64 + 5;
        let (out, _) = read_range(&log.0, since, None, agent().into(), false)
            .await
            .unwrap();
        assert_eq!(&out[..big.len() - 5], &big.as_bytes()[5..]);
        assert_eq!(&out[big.len() - 5..], a.as_bytes());
        // With --until inside the big line: the marker completes it.
        let (out, off) = read_range(&log.0, 0, Some(a.len() as u64 + 10), agent().into(), false)
            .await
            .unwrap();
        let mut want = a.as_bytes().to_vec();
        want.extend(marker(big.len() as u64));
        assert_eq!(out, want);
        assert_eq!(off, (a.len() + big.len()) as u64);
    }

    #[tokio::test]
    async fn reader_follows_a_growing_log() {
        let log = TempLog::new("follow", b"{\"type\":\"agent_end\",");
        let mut r = RangeReader::open(&log.0, 0, None, agent().into())
            .await
            .unwrap();
        let mut out = Vec::new();
        r.pump(&log.0, usize::MAX, false, &mut out).await.unwrap();
        assert!(out.is_empty());
        assert_eq!(r.offset(), 0);
        std::fs::write(&log.0, b"{\"type\":\"agent_end\",\"m\":1}\nok\xe2\x82").unwrap();
        r.pump(&log.0, usize::MAX, false, &mut out).await.unwrap();
        let mut expected = marker(27);
        expected.extend(b"ok");
        assert_eq!(out, expected);
        // The truncated UTF-8 char is held back.
        assert_eq!(r.offset(), 29);
        assert_eq!(r.read_pos(), 31);
    }

    /// One pump from `since` of at most `max` bytes: output, offset, more.
    async fn pump_once(
        log: &TempLog,
        since: u64,
        max: usize,
        finished: bool,
        rules: Vec<SkipRule>,
    ) -> (Vec<u8>, u64, bool) {
        let mut r = RangeReader::open(&log.0, since, None, rules.into())
            .await
            .unwrap();
        let mut out = Vec::new();
        let more = r.pump(&log.0, max, finished, &mut out).await.unwrap();
        (out, r.offset(), more)
    }

    #[tokio::test]
    async fn pump_holds_back_partial_sequences_until_finished() {
        let log = TempLog::new("held", b"one\ntwo\x1b[3");
        // A running session: the partial escape is held back.
        assert_eq!(
            pump_once(&log, 0, usize::MAX, false, Vec::new()).await,
            (b"one\ntwo".to_vec(), 7, false)
        );
        // A finished session's log is complete: nothing is held back.
        assert_eq!(
            pump_once(&log, 4, usize::MAX, true, Vec::new()).await,
            (b"two\x1b[3".to_vec(), 10, false)
        );
        // A capped read reports that more follows and still holds back.
        assert_eq!(
            pump_once(&log, 0, 9, true, Vec::new()).await,
            (b"one\ntwo".to_vec(), 7, true)
        );
        assert_eq!(
            pump_once(&log, 10, usize::MAX, false, Vec::new()).await,
            (Vec::new(), 10, false)
        );
        // Pumping on in capped steps reaches the same end.
        let mut r = RangeReader::open(&log.0, 0, None, LineOptions::default())
            .await
            .unwrap();
        let mut out = Vec::new();
        while r.pump(&log.0, 2, true, &mut out).await.unwrap() {}
        assert_eq!((out, r.offset()), (b"one\ntwo\x1b[3".to_vec(), 10));
        // A missing log reads as empty at the requested offset.
        let path = log.0.clone();
        drop(log);
        let mut r = RangeReader::open(&path, 3, None, LineOptions::default())
            .await
            .unwrap();
        let mut out = Vec::new();
        assert!(!r.pump(&path, usize::MAX, false, &mut out).await.unwrap());
        assert_eq!((out, r.offset()), (Vec::new(), 3));
    }

    #[tokio::test]
    async fn finished_releases_unfinished_skip_lines_unchanged() {
        let done = "{\"a\":\"b\"}\n";
        // A matched line without its LF, longer than the head, and an
        // undecided head: held back while running, output as is once
        // finished.
        let matched = format!("{{\"type\":\"agent_end\",\"m\":\"{}", "z".repeat(3000));
        for tail in [matched.as_str(), "{\"type\":\"agen"] {
            let input = format!("{done}{tail}");
            let log = TempLog::new("release", input.as_bytes());
            assert_eq!(
                pump_once(&log, 0, usize::MAX, false, agent()).await,
                (done.as_bytes().to_vec(), done.len() as u64, false)
            );
            assert_eq!(
                pump_once(&log, 0, usize::MAX, true, agent()).await,
                (input.as_bytes().to_vec(), input.len() as u64, false)
            );
            // Also when the line was held across capped pumps.
            let mut r = RangeReader::open(&log.0, 0, None, agent().into())
                .await
                .unwrap();
            let mut out = Vec::new();
            while r.pump(&log.0, 700, true, &mut out).await.unwrap() {}
            assert_eq!((out, r.offset()), (input.into_bytes(), r.read_pos()));
        }
        // A complete matched line is still replaced.
        let input = format!("{{\"type\":\"agent_end\"}}\n{done}");
        let log = TempLog::new("complete", input.as_bytes());
        let mut expected = marker(21);
        expected.extend(done.as_bytes());
        assert_eq!(
            pump_once(&log, 0, usize::MAX, true, agent()).await,
            (expected, input.len() as u64, false)
        );
    }

    #[tokio::test]
    async fn reader_resumes_at_the_end_of_a_shorter_recreated_log() {
        // Held state before the log is replaced: an undecided matching line
        // in the filter and a truncated UTF-8 char in the carry.
        let log = TempLog::new("recreate", b"ok\n{\"type\":\"agent_end\",\"m\":\"\xe2\x82");
        let mut r = RangeReader::open(&log.0, 0, None, agent().into())
            .await
            .unwrap();
        let mut out = Vec::new();
        r.pump(&log.0, usize::MAX, false, &mut out).await.unwrap();
        assert_eq!(out, b"ok\n");
        assert_eq!((r.offset(), r.read_pos()), (3, 30));

        // Replaced by a shorter log that ends inside a line: nothing of it is
        // output, and its first partial line is not judged.
        out.clear();
        std::fs::write(&log.0, b"{\"type\":").unwrap();
        r.pump(&log.0, usize::MAX, false, &mut out).await.unwrap();
        assert!(out.is_empty());
        assert_eq!((r.offset(), r.read_pos()), (8, 8));
        let tail = b"\"agent_end\"}\n{\"type\":\"agent_end\"}\nnext\n";
        let mut grown = b"{\"type\":".to_vec();
        grown.extend(tail);
        std::fs::write(&log.0, &grown).unwrap();
        r.pump(&log.0, usize::MAX, false, &mut out).await.unwrap();
        let mut expected = b"\"agent_end\"}\n".to_vec();
        expected.extend(marker(21));
        expected.extend(b"next\n");
        assert_eq!(out, expected);
        assert_eq!(r.offset(), grown.len() as u64);

        // Replaced by a shorter log that ends at a line start: its next line
        // is judged.
        out.clear();
        std::fs::write(&log.0, b"a\n").unwrap();
        r.pump(&log.0, usize::MAX, false, &mut out).await.unwrap();
        assert!(out.is_empty());
        assert_eq!(r.offset(), 2);
        std::fs::write(&log.0, b"a\n{\"type\":\"agent_end\"}\n").unwrap();
        r.pump(&log.0, usize::MAX, false, &mut out).await.unwrap();
        assert_eq!(out, marker(21));
    }

    #[tokio::test]
    async fn reader_holds_back_a_long_unterminated_escape_across_chunks() {
        // An OSC run spanning several chunks is held back whole until its
        // terminator arrives, then output unchanged.
        let mut osc = b"\x1b]1337;File=".to_vec();
        osc.extend(vec![b'A'; CHUNK * 3]);
        let mut input = b"pre\xe2\x82\xac".to_vec();
        input.extend(&osc);
        let log = TempLog::new("osc", &input);
        let mut r = RangeReader::open(&log.0, 0, None, LineOptions::default())
            .await
            .unwrap();
        let mut out = Vec::new();
        r.pump(&log.0, usize::MAX, false, &mut out).await.unwrap();
        assert_eq!(out, b"pre\xe2\x82\xac");
        assert_eq!(r.offset(), 6);
        assert_eq!(r.read_pos(), input.len() as u64);

        // More payload, then the terminator in a later poll.
        let mut grown = input.clone();
        grown.extend(vec![b'B'; CHUNK + 7]);
        std::fs::write(&log.0, &grown).unwrap();
        r.pump(&log.0, usize::MAX, false, &mut out).await.unwrap();
        assert_eq!(r.offset(), 6);
        grown.extend(b"\x07done\x1b[3");
        std::fs::write(&log.0, &grown).unwrap();
        r.pump(&log.0, usize::MAX, false, &mut out).await.unwrap();
        // The trailing CSI without its final byte stays held back.
        assert_eq!(out, grown[..grown.len() - 3]);
        assert_eq!(r.offset(), grown.len() as u64 - 3);

        // A CSI run is held the same way; a new ESC in a later chunk ends the
        // fast path and is judged on its own.
        let mut csi = b"x\x1b[".to_vec();
        csi.extend(vec![b'1'; CHUNK * 2]);
        csi.extend(b"m\x1b]0;t");
        let log = TempLog::new("csi", &csi);
        let (out, off) = read_range(&log.0, 0, None, LineOptions::default(), false)
            .await
            .unwrap();
        assert_eq!(out, csi[..csi.len() - 5]);
        assert_eq!(off, csi.len() as u64 - 5);
    }

    #[tokio::test]
    async fn reader_does_not_leak_a_split_apc_payload_into_decoded_text() {
        let first = b"img:\x1b_Gf=100,a=T;AAAABBBB".to_vec();
        let log = TempLog::new("apc", &first);
        let mut r = RangeReader::open(&log.0, 0, None, LineOptions::default())
            .await
            .unwrap();
        let mut piece = Vec::new();
        r.pump(&log.0, usize::MAX, false, &mut piece).await.unwrap();
        assert_eq!(piece, b"img:");
        let mut text = crate::logfile::decode(&piece, false);
        let mut grown = first.clone();
        grown.extend(b"CCCC\x1b\\ done\n");
        std::fs::write(&log.0, &grown).unwrap();
        piece.clear();
        r.pump(&log.0, usize::MAX, false, &mut piece).await.unwrap();
        text.push_str(&crate::logfile::decode(&piece, false));
        assert_eq!(text, "img: done\n");
        assert_eq!(r.offset(), grown.len() as u64);
    }

    #[tokio::test]
    async fn reader_does_not_leak_a_split_nf_escape_final_into_decoded_text() {
        // `tput sgr0` under xterm emits `ESC ( B ESC [ m`; a read boundary
        // after `ESC (` (or after a further intermediate) must not output the
        // final byte as text.
        for (first, second) in [
            (&b"a\x1b("[..], &b"Bb\x1b[m\n"[..]),
            (b"a\x1b$", b"(Bb\n"),
            (b"a\x1b$(", b"Bb\n"),
        ] {
            let log = TempLog::new("nf", first);
            let mut r = RangeReader::open(&log.0, 0, None, LineOptions::default())
                .await
                .unwrap();
            let mut piece = Vec::new();
            r.pump(&log.0, usize::MAX, false, &mut piece).await.unwrap();
            assert_eq!(piece, b"a");
            let mut text = crate::logfile::decode(&piece, false);
            let mut grown = first.to_vec();
            grown.extend(second);
            std::fs::write(&log.0, &grown).unwrap();
            piece.clear();
            r.pump(&log.0, usize::MAX, false, &mut piece).await.unwrap();
            text.push_str(&crate::logfile::decode(&piece, false));
            assert_eq!(text, crate::logfile::decode(&grown, false));
            assert_eq!(text, "ab\n");
            assert_eq!(r.offset(), grown.len() as u64);
        }
    }

    #[tokio::test]
    async fn reader_outputs_an_escape_held_past_the_cap() {
        // A stray OSC start followed by plain text that never terminates it.
        let cap = 1000;
        let mut input = b"x\x1b]0;".to_vec();
        input.extend(vec![b'a'; cap + 700]);
        input.extend("\nmore €\n".as_bytes());
        let log = TempLog::new("cap", &input);
        let mut r = RangeReader::open(&log.0, 0, None, LineOptions::default())
            .await
            .unwrap();
        r.hold_max = cap;
        let mut out = Vec::new();
        let step = 300;
        loop {
            let more = r.pump(&log.0, step, false, &mut out).await.unwrap();
            assert!(r.carry.len() <= cap + step, "carry {}", r.carry.len());
            if !more {
                break;
            }
        }
        assert_eq!(out, input);
        assert_eq!(r.offset(), input.len() as u64);
        assert!(r.carry.is_empty() && r.carry_esc.is_none());

        // Within the cap the run is still held back, and a truncated UTF-8
        // char at the end of a run that reaches the cap stays held back.
        let mut input = b"x\x1b]0;".to_vec();
        input.extend(vec![b'a'; cap - 10]);
        let log = TempLog::new("cap-held", &input);
        let mut r = RangeReader::open(&log.0, 0, None, LineOptions::default())
            .await
            .unwrap();
        r.hold_max = cap;
        let mut out = Vec::new();
        r.pump(&log.0, usize::MAX, false, &mut out).await.unwrap();
        assert_eq!((out.as_slice(), r.offset()), (&b"x"[..], 1));
        input.extend(vec![b'b'; 20]);
        input.extend(&"€".as_bytes()[..2]);
        std::fs::write(&log.0, &input).unwrap();
        r.pump(&log.0, usize::MAX, false, &mut out).await.unwrap();
        assert_eq!(out, input[..input.len() - 2]);
        assert_eq!(r.carry, "€".as_bytes()[..2]);
        assert!(r.carry_esc.is_none());
    }

    fn partial(skip_json: Vec<SkipRule>) -> LineOptions {
        LineOptions {
            skip_json,
            skip_partial: true,
        }
    }

    #[test]
    fn filter_skip_partial_replaces_the_first_partial_line() {
        // Start inside a line: its rest (13 bytes incl. LF) becomes a marker.
        let input = b"\"agent_end\"}\n{\"type\":\"agent_end\"}\nok\n";
        for step in [1, 2, 5, 13, 14, input.len()] {
            let mut f = LineFilter::new(partial(Vec::new()), 100, false);
            let mut out = Vec::new();
            for piece in input.chunks(step) {
                f.feed(piece, &mut out);
            }
            let mut expected = marker(13);
            expected.extend(b"{\"type\":\"agent_end\"}\nok\n");
            assert_eq!(out, expected, "step {step}");
            assert_eq!(f.committed(), 100 + input.len() as u64);
            // With --skip-json the following lines are judged as usual.
            let mut f = LineFilter::new(partial(agent()), 100, false);
            let mut out = Vec::new();
            for piece in input.chunks(step) {
                f.feed(piece, &mut out);
            }
            let mut expected = marker(13);
            expected.extend(marker(21));
            expected.extend(b"ok\n");
            assert_eq!(out, expected, "step {step}");
        }
        // At a line start the option does nothing.
        let mut f = LineFilter::new(partial(Vec::new()), 100, true);
        let mut out = Vec::new();
        f.feed(input, &mut out);
        assert_eq!(out, input);
        // Without its LF the partial line is held back.
        let mut f = LineFilter::new(partial(Vec::new()), 7, false);
        let mut out = Vec::new();
        f.feed(b"abc", &mut out);
        assert!(out.is_empty());
        assert_eq!(f.committed(), 7);
        f.feed(b"de\nf", &mut out);
        let mut expected = marker(6);
        expected.extend(b"f");
        assert_eq!(out, expected);
        assert_eq!(f.committed(), 14);
    }

    async fn partial_range(log: &TempLog, since: u64, until: Option<u64>) -> (Vec<u8>, u64) {
        read_range(&log.0, since, until, partial(Vec::new()), false)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn range_with_skip_partial() {
        // Lines: "aaa\n" [0,4), "bbbbbb\n" [4,11), "cc\n" [11,14).
        let log = TempLog::new("partial", b"aaa\nbbbbbb\ncc\n");
        let rest = |m: u64, tail: &[u8]| {
            let mut v = marker(m);
            v.extend(tail);
            v
        };
        assert_eq!(partial_range(&log, 5, None).await, (rest(6, b"cc\n"), 14));
        assert_eq!(partial_range(&log, 10, None).await, (rest(1, b"cc\n"), 14));
        // At 0 or a line start: unchanged.
        assert_eq!(
            partial_range(&log, 0, None).await,
            (b"aaa\nbbbbbb\ncc\n".to_vec(), 14)
        );
        assert_eq!(
            partial_range(&log, 4, None).await,
            (b"bbbbbb\ncc\n".to_vec(), 14)
        );
        assert_eq!(partial_range(&log, 14, None).await, (Vec::new(), 14));
        // --until inside or at the end of the partial line: just the marker.
        assert_eq!(partial_range(&log, 5, Some(6)).await, (marker(6), 11));
        assert_eq!(partial_range(&log, 5, Some(11)).await, (marker(6), 11));
        assert_eq!(
            partial_range(&log, 5, Some(12)).await,
            (rest(6, b"cc\n"), 14)
        );
        // --until at or before --since: the line holding until - 1 runs into
        // --since, so the marker completes it; or the range already ended.
        assert_eq!(partial_range(&log, 6, Some(5)).await, (marker(5), 11));
        assert_eq!(partial_range(&log, 6, Some(3)).await, (Vec::new(), 6));
    }

    #[tokio::test]
    async fn skip_partial_counts_a_long_line_without_holding_it() {
        // A partial line over several chunks with an unterminated OSC run in
        // it, still being written: nothing is output or kept.
        let mut input = b"head\nabcdefg\x1b]0;".to_vec();
        input.extend(vec![b'z'; CHUNK * 3]);
        let log = TempLog::new("partial-long", &input);
        let since = 7;
        let mut r = RangeReader::open(&log.0, since, None, partial(Vec::new()))
            .await
            .unwrap();
        let mut out = Vec::new();
        r.pump(&log.0, usize::MAX, false, &mut out).await.unwrap();
        assert!(out.is_empty());
        assert_eq!(r.offset(), since);
        assert!(r.carry.is_empty());
        // Its LF arrives (follow): one marker, then the next lines as usual.
        let mut grown = input.clone();
        grown.extend(b"\nnext\x1b]0;t");
        std::fs::write(&log.0, &grown).unwrap();
        r.pump(&log.0, usize::MAX, false, &mut out).await.unwrap();
        let line_end = input.len() as u64 + 1;
        let mut expected = marker(line_end - since);
        expected.extend(b"next");
        assert_eq!(out, expected);
        assert_eq!(r.offset(), line_end + 4);

        // Without its LF: held back while running, output unchanged once the
        // session has finished.
        std::fs::write(&log.0, &input).unwrap();
        let (out, off) = partial_range(&log, since, None).await;
        assert_eq!((out.len(), off), (0, since));
        let (out, off) = read_range(&log.0, since, None, partial(Vec::new()), true)
            .await
            .unwrap();
        assert_eq!(out, &input[since as usize..]);
        assert_eq!(off, input.len() as u64);
    }

    #[tokio::test]
    async fn skipped_line_with_an_unterminated_escape_is_not_held() {
        // A matched line whose escape run never ends before its LF: replaced
        // at its LF, without waiting for the escape terminator.
        let input = b"{\"type\":\"agent_end\",\"m\":\"\x1b]0;x\"}\nok\n";
        let log = TempLog::new("skip-esc", input);
        let (out, off) = read_range(&log.0, 0, None, agent().into(), false)
            .await
            .unwrap();
        let mut expected = marker(input.len() as u64 - 3);
        expected.extend(b"ok\n");
        assert_eq!((out, off), (expected, input.len() as u64));
    }

    /// A JSONL line `{"type":ty,"p":"xx.."}` + LF of exactly `n` bytes, or
    /// `n - 1` bytes `k` + LF if `n` is too short for that.
    fn line(ty: &str, n: usize) -> Vec<u8> {
        let head = format!("{{\"type\":\"{ty}\",\"p\":\"");
        if n < head.len() + 3 {
            let mut v = vec![b'k'; n - 1];
            v.push(b'\n');
            return v;
        }
        let mut v = head.into_bytes();
        v.resize(n - 3, b'x');
        v.extend(b"\"}\n");
        v
    }

    fn skip(n: usize) -> Vec<u8> {
        line("agent_end", n)
    }

    fn keep(n: usize) -> Vec<u8> {
        line("message_update", n)
    }

    /// Expand the markers of `out`, read from `since`, and check that every
    /// other byte is the original one at its offset and that the output ends
    /// at `offset`. Returns the number of bytes that are not markers.
    fn assert_exact(orig: &[u8], since: u64, out: &[u8], offset: u64) -> u64 {
        let mut pos = since as usize;
        let mut kept = 0;
        for l in out.split_inclusive(|&b| b == b'\n') {
            if let Some(n) = l
                .strip_prefix(b"\x1b_babysit-skip:")
                .and_then(|r| r.strip_suffix(b"\x1b\\\n"))
            {
                pos += std::str::from_utf8(n).unwrap().parse::<usize>().unwrap();
            } else {
                assert_eq!(l, &orig[pos..pos + l.len()], "bytes at {pos}");
                pos += l.len();
                kept += l.len() as u64;
            }
        }
        assert_eq!(pos as u64, offset);
        kept
    }

    /// [`last_kept_start`] from the definition, for a complete log in memory
    /// whose last line ends with an LF.
    /// `all_starts` are the log's line starts.
    fn reference_start(
        bytes: &[u8],
        all_starts: &[u64],
        since: u64,
        until: u64,
        target: u64,
    ) -> u64 {
        let u = until.min(bytes.len() as u64);
        let starts: Vec<u64> = all_starts
            .iter()
            .copied()
            .filter(|&p| p >= since && p < u)
            .collect();
        if starts.is_empty() {
            return since;
        }
        let lf = (u - 1..bytes.len() as u64)
            .find(|&i| bytes[i as usize] == b'\n')
            .unwrap();
        let mut end = lf + 1;
        let mut total = 0;
        for &p in starts.iter().rev() {
            if scan_head(&agent(), &bytes[p as usize..end as usize]) != Head::Match {
                total += end - p;
            }
            if total >= target {
                return p;
            }
            end = p;
        }
        starts[0]
    }

    async fn last_kept(
        log: &TempLog,
        since: u64,
        until: u64,
        target: u64,
        finished: bool,
    ) -> (u64, Vec<u8>, u64) {
        let start = last_kept_start(&log.0, since, until, &agent(), target, finished)
            .await
            .unwrap();
        let (out, off) = read_last_kept(&log.0, since, until, agent(), target, finished)
            .await
            .unwrap();
        (start, out, off)
    }

    #[tokio::test]
    async fn last_kept_in_dense_output_starts_near_until() {
        let bytes: Vec<u8> = (0..100).flat_map(|_| keep(100)).collect();
        let log = TempLog::new("last-dense", &bytes);
        let len = bytes.len() as u64;
        let (start, out, off) = last_kept(&log, 0, len, 1000, false).await;
        assert_eq!(start, len - 1000);
        let mut expected = marker(len - 1000);
        expected.extend(&bytes[(len - 1000) as usize..]);
        assert_eq!((out, off), (expected, len));
        // A target that is not a whole number of lines takes one more line.
        let (start, out, off) = last_kept(&log, 0, len, 1001, false).await;
        assert_eq!(start, len - 1100);
        assert_eq!(assert_exact(&bytes, 0, &out, off), 1100);
        // --until inside a line: that line counts whole and ends the output.
        let (start, out, off) = last_kept(&log, 0, 5050, 250, false).await;
        assert_eq!((start, off), (4800, 5100));
        assert_eq!(assert_exact(&bytes, 0, &out, off), 300);
    }

    #[tokio::test]
    async fn last_kept_goes_back_past_huge_skipped_lines() {
        let mut bytes: Vec<u8> = (0..10).flat_map(|_| keep(100)).collect();
        for n in [3 * CHUNK + 5, 2 * CHUNK - 1, CHUNK + 1000] {
            bytes.extend(skip(n));
        }
        let tail = bytes.len() as u64;
        bytes.extend(keep(100));
        bytes.extend(keep(100));
        let log = TempLog::new("last-huge", &bytes);
        let len = bytes.len() as u64;
        let (start, out, off) = last_kept(&log, 0, len, 300, false).await;
        assert_eq!(start, 900);
        assert_eq!(off, len);
        assert_eq!(assert_exact(&bytes, 0, &out, off), 300);
        // marker [0, 900), one kept line, three markers, two kept lines.
        let mut expected = marker(900);
        expected.extend(keep(100));
        for n in [3 * CHUNK + 5, 2 * CHUNK - 1, CHUNK + 1000] {
            expected.extend(marker(n as u64));
        }
        expected.extend(keep(100));
        expected.extend(keep(100));
        assert_eq!(out, expected);
        // Exactly the kept bytes after the skipped lines: they are enough.
        let (start, _, _) = last_kept(&log, 0, len, 200, false).await;
        assert_eq!(start, tail);
        // --until inside the last skipped line: it counts nothing.
        let (start, out, off) = last_kept(&log, 0, tail - 10, 150, false).await;
        assert_eq!((start, off), (800, tail));
        assert_eq!(assert_exact(&bytes, 0, &out, off), 200);
    }

    #[tokio::test]
    async fn last_kept_never_reached_starts_at_the_first_line_start() {
        // Lines: "aaa\n" [0,4), "bbbbbb\n" [4,11), skipped [11,61), "cc\n".
        let mut bytes = b"aaa\nbbbbbb\n".to_vec();
        bytes.extend(skip(50));
        bytes.extend(b"cc\n");
        let log = TempLog::new("last-never", &bytes);
        let len = bytes.len() as u64;
        // From inside a line: the partial line becomes the first marker.
        let (start, out, off) = last_kept(&log, 6, len, 1 << 20, false).await;
        assert_eq!(start, 11);
        let mut expected = marker(5);
        expected.extend(marker(50));
        expected.extend(b"cc\n");
        assert_eq!((out, off), (expected, len));
        // From a line start: S == since, nothing extra.
        let (start, out, off) = last_kept(&log, 4, len, 1 << 20, false).await;
        assert_eq!(start, 4);
        let mut expected = b"bbbbbb\n".to_vec();
        expected.extend(marker(50));
        expected.extend(b"cc\n");
        assert_eq!((out, off), (expected, len));
        // From 0 (a line start without an LF before it).
        let (start, out, off) = last_kept(&log, 0, len, 1 << 20, false).await;
        assert_eq!(start, 0);
        assert_eq!(assert_exact(&bytes, 0, &out, off), 4 + 7 + 3);
        // Reached exactly at since.
        let (start, _, _) = last_kept(&log, 4, len, 10, false).await;
        assert_eq!(start, 4);
    }

    #[tokio::test]
    async fn last_kept_partial_first_line() {
        // Lines: "aaa\n" [0,4), "bbbbbb\n" [4,11), "cc\n" [11,14).
        let bytes = b"aaa\nbbbbbb\ncc\n";
        let log = TempLog::new("last-partial", bytes);
        // The target is reached at the next line: one marker for the partial
        // line, as --skip-partial.
        assert_eq!(
            last_kept(&log, 5, 14, 3, false).await,
            (11, [marker(6), b"cc\n".to_vec()].concat(), 14)
        );
        // No line starts in (since, until): the partial line is the only one.
        assert_eq!(last_kept(&log, 5, 9, 3, false).await, (5, marker(6), 11));
        // Degenerate ranges behave as --until with --skip-partial.
        assert_eq!(last_kept(&log, 6, 5, 3, false).await, (6, marker(5), 11));
        assert_eq!(last_kept(&log, 6, 3, 3, false).await, (6, Vec::new(), 6));
        assert_eq!(
            last_kept(&log, 14, 20, 3, false).await,
            (14, Vec::new(), 14)
        );
        assert_eq!(last_kept(&log, 30, 40, 3, false).await.0, 30);
    }

    #[tokio::test]
    async fn last_kept_unfinished_last_line() {
        let mut bytes = keep(100);
        bytes.extend(keep(100));
        // A matching line without its LF: held back while running.
        let mut grown = bytes.clone();
        grown.extend(&skip(5000)[..4000]);
        let log = TempLog::new("last-unfinished", &grown);
        let len = grown.len() as u64;
        let (start, out, off) = last_kept(&log, 0, len, 150, false).await;
        assert_eq!((start, off), (0, 200));
        assert_eq!(out, bytes);
        // Once the session has finished it is output unchanged, so it counts.
        let (start, out, off) = last_kept(&log, 0, len, 150, true).await;
        assert_eq!((start, off), (200, len));
        assert_eq!(assert_exact(&grown, 0, &out, off), 4000);
        // A line that does not match counts as it arrives.
        let mut grown = bytes.clone();
        grown.extend(&keep(5000)[..4000]);
        let log = TempLog::new("last-unfinished-keep", &grown);
        let (start, _, off) = last_kept(&log, 0, len, 150, false).await;
        assert_eq!((start, off), (200, len));
    }

    #[tokio::test]
    async fn last_kept_matches_the_definition() {
        // Line lengths around HEAD_LIMIT and CHUNK, so heads and lines cross
        // the backward scan's chunk boundaries.
        let sizes = [
            1,
            2,
            40,
            HEAD_LIMIT - 1,
            HEAD_LIMIT,
            HEAD_LIMIT + 1,
            CHUNK - 3,
            CHUNK + 1,
            2 * CHUNK + 7,
        ];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut bytes = Vec::new();
        for _ in 0..24 {
            let n = sizes[next() as usize % sizes.len()];
            bytes.extend(if next() % 3 == 0 { keep(n) } else { skip(n) });
        }
        let log = TempLog::new("last-reference", &bytes);
        let len = bytes.len() as u64;
        let all_starts: Vec<u64> = (0..len)
            .filter(|&p| p == 0 || bytes[p as usize - 1] == b'\n')
            .collect();
        for _ in 0..60 {
            let since = next() % len;
            let until = since + 1 + next() % (len - since + 10);
            let target =
                [1, 100, HEAD_LIMIT as u64, CHUNK as u64, 3 * CHUNK as u64][next() as usize % 5];
            let (start, out, off) = last_kept(&log, since, until, target, false).await;
            assert_eq!(
                start,
                reference_start(&bytes, &all_starts, since, until, target),
                "since {since} until {until} target {target}"
            );
            let (_, end) = read_range(&log.0, since, Some(until), LineOptions::default(), true)
                .await
                .unwrap();
            assert_eq!(off, end);
            assert_exact(&bytes, since, &out, off);
        }
    }

    #[tokio::test]
    async fn raw_range_is_byte_exact() {
        let input = b"a\xff\xfeb\n\x1b[31mred\x1b[0m\nend";
        let log = TempLog::new("exact", input);
        let (out, off) = read_range(&log.0, 0, None, LineOptions::default(), false)
            .await
            .unwrap();
        assert_eq!(out, input);
        assert_eq!(off, input.len() as u64);
    }

    /// A log with the lost range `[start, end)` as a hole (NULs) and its row.
    fn log_with_gap(label: &str, before: &[u8], lost: usize, after: &[u8]) -> TempLog {
        let mut bytes = before.to_vec();
        bytes.extend(std::iter::repeat_n(0, lost));
        bytes.extend_from_slice(after);
        let log = TempLog::new(label, &bytes);
        let (start, end) = (before.len(), before.len() + lost);
        std::fs::write(gaps_path(&log.0), format!("[{start},{end}]\n[x\n")).unwrap();
        log
    }

    #[test]
    fn gaps_are_sorted_merged_and_tolerate_bad_rows() {
        let log = TempLog::new("gaps", b"");
        assert_eq!(read_gaps(&log.0).unwrap(), vec![]);
        std::fs::write(
            gaps_path(&log.0),
            "[10,20]\n[2,4]\n[15,30]\n[5,5]\nnope\n[40,4",
        )
        .unwrap();
        assert_eq!(read_gaps(&log.0).unwrap(), vec![(2, 4), (10, 30)]);
    }

    /// A reader skips a hole: what it held back is output, then one marker
    /// for the lost bytes, and offsets stay exact after it.
    #[tokio::test]
    async fn reader_skips_a_lost_range_with_a_marker() {
        let log = log_with_gap("gap-read", b"one\ntw", 5, b"o\nthree\n");
        let mut expected = b"one\ntw".to_vec();
        expected.extend(lost_marker(5));
        expected.extend(b"o\nthree\n");
        let (out, offset) = read_range(&log.0, 0, None, LineOptions::default(), false)
            .await
            .unwrap();
        assert_eq!((out, offset), (expected, 19));
        // From inside the range: the marker counts only the rest.
        let (out, offset) = read_range(&log.0, 8, None, LineOptions::default(), false)
            .await
            .unwrap();
        let mut expected = lost_marker(3);
        expected.extend(b"o\nthree\n");
        assert_eq!((out, offset), (expected, 19));
        // `--until` inside the range ends at the first LF after it.
        let (out, offset) = read_range(&log.0, 0, Some(8), LineOptions::default(), false)
            .await
            .unwrap();
        let mut expected = b"one\ntw".to_vec();
        expected.extend(lost_marker(5));
        expected.extend(b"o\n");
        assert_eq!((out, offset), (expected, 13));
        // Skip rules restart after the hole: the line there is partial.
        let opts = LineOptions {
            skip_json: rules(&["type=x"]),
            skip_partial: false,
        };
        let (out, _) = read_range(&log.0, 0, None, opts, false).await.unwrap();
        assert!(out.ends_with(b"o\nthree\n"), "{out:?}");
    }

    /// A hole whose row is written but which the log does not reach yet
    /// stops the reader before it; it continues once the hole is made.
    #[tokio::test]
    async fn reader_waits_for_a_hole_being_made() {
        let log = TempLog::new("gap-wait", b"abc");
        std::fs::write(gaps_path(&log.0), "[3,8]\n").unwrap();
        let mut reader = RangeReader::open(&log.0, 0, None, LineOptions::default())
            .await
            .unwrap();
        let mut out = Vec::new();
        assert!(
            !reader
                .pump(&log.0, usize::MAX, false, &mut out)
                .await
                .unwrap()
        );
        assert_eq!((out.as_slice(), reader.offset()), (&b"abc"[..], 3));
        let mut bytes = b"abc".to_vec();
        bytes.extend([0; 5]);
        bytes.extend(b"de");
        std::fs::write(&log.0, bytes).unwrap();
        out.clear();
        reader
            .pump(&log.0, usize::MAX, false, &mut out)
            .await
            .unwrap();
        let mut expected = lost_marker(5);
        expected.extend(b"de");
        assert_eq!((out, reader.offset()), (expected, 10));
    }

    /// `--last-kept` never scans back into a hole; the line after the hole
    /// is partial (its start was lost), so it starts at the next line.
    #[tokio::test]
    async fn last_kept_stops_at_a_lost_range() {
        let log = log_with_gap("gap-kept", b"aaaa\nbbbb\n", 4, b"cc\ndd\n");
        let (out, offset) = read_last_kept(&log.0, 0, 20, vec![], 1000, true)
            .await
            .unwrap();
        let mut expected = marker(17);
        expected.extend(b"dd\n");
        assert_eq!((out, offset), (expected, 20));
    }

    /// Output from the worker's memory continues the read past the end of
    /// the log; once the log catches up, reading continues after it without
    /// repeating it.
    #[tokio::test]
    async fn reader_continues_with_output_from_memory() {
        let log = TempLog::new("memory", b"one\n");
        let mut r = RangeReader::open(&log.0, 0, None, LineOptions::default())
            .await
            .unwrap();
        let mut out = Vec::new();
        r.pump(&log.0, usize::MAX, false, &mut out).await.unwrap();
        r.take_from_memory(b"two\nthr", &mut out);
        assert_eq!((out.as_slice(), r.read_pos()), (&b"one\ntwo\nthr"[..], 11));
        // The log is still behind: nothing more, and it is not "replaced".
        assert!(!r.pump(&log.0, usize::MAX, false, &mut out).await.unwrap());
        assert_eq!(r.read_pos(), 11);
        std::fs::write(&log.0, b"one\ntwo\nthree\n").unwrap();
        r.pump(&log.0, usize::MAX, false, &mut out).await.unwrap();
        assert_eq!(out, b"one\ntwo\nthree\n");
        // Lost output the log has no hole for yet.
        r.skip_lost(&log.0, 20, &mut out).await.unwrap();
        r.take_from_memory(b"x\n", &mut out);
        let mut expected = b"one\ntwo\nthree\n".to_vec();
        expected.extend(lost_marker(6));
        expected.extend(b"x\n");
        assert_eq!((out, r.offset()), (expected, 22));
    }

    /// A read opened past the end of the log (a `send` offset while the log
    /// is behind) waits instead of reading the old output; skip rules learn
    /// whether it starts at a line start from the byte before it.
    #[tokio::test]
    async fn reader_opened_past_the_log_waits_for_it() {
        let log = TempLog::new("ahead", b"old\n");
        let mut r = RangeReader::open(&log.0, 6, None, agent().into())
            .await
            .unwrap();
        let mut out = Vec::new();
        assert!(!r.pump(&log.0, usize::MAX, false, &mut out).await.unwrap());
        assert!(out.is_empty());
        assert_eq!(r.prev_byte_needed(), Some(5));
        r.set_prev_byte(b'\n');
        r.take_from_memory(b"{\"type\":\"agent_end\"}\nok\n", &mut out);
        let mut expected = marker(21);
        expected.extend(b"ok\n");
        assert_eq!(out, expected);

        // The log catches up: a line start is judged from the log.
        let log = TempLog::new("ahead-log", b"old\n");
        let mut r = RangeReader::open(&log.0, 4, None, agent().into())
            .await
            .unwrap();
        std::fs::write(&log.0, b"old\nzz\n").unwrap();
        let mut r6 = RangeReader::open(&log.0, 9, None, agent().into())
            .await
            .unwrap();
        let mut out = Vec::new();
        r.pump(&log.0, usize::MAX, false, &mut out).await.unwrap();
        assert_eq!(out, b"zz\n");
        std::fs::write(&log.0, b"old\nzz\n{\"type\":\"agent_end\"}\n").unwrap();
        out.clear();
        r6.pump(&log.0, usize::MAX, false, &mut out).await.unwrap();
        // 9 is inside the line: passed on unjudged.
        assert_eq!(out, b"type\":\"agent_end\"}\n");

        // A finished session's shorter log was replaced: resume at its end.
        let log = TempLog::new("ahead-done", b"abc");
        let mut r = RangeReader::open(&log.0, 10, None, LineOptions::default())
            .await
            .unwrap();
        r.pump(&log.0, usize::MAX, true, &mut out).await.unwrap();
        assert_eq!(r.offset(), 3);
        let mut r = RangeReader::open(&log.0, 10, None, LineOptions::default())
            .await
            .unwrap();
        r.resync(&log.0).await.unwrap();
        assert_eq!(r.read_pos(), 3);
    }
}
