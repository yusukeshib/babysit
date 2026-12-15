//! Terminal status queries in a command's output.
//!
//! A program can ask its terminal for its status (`ESC [ 5 n`) or for the
//! cursor position (`ESC [ 6 n`, which the terminal answers with
//! `ESC [ row ; col R`). Some block until the answer arrives: the Windows
//! console host (ConPTY), which WSL puts between a PTY and a Windows program,
//! asks for the cursor position at startup and prints nothing before it gets
//! the reply.
//!
//! The worker is the session's terminal, as tmux is for its panes: it answers
//! these queries from its virtual screen whether or not a client is attached
//! (see `pane`). An attached client therefore strips them from the output it
//! shows ([`QueryScanner::strip`]); otherwise the client's terminal would
//! answer as well, and also answer queries replayed from the backlog, and the
//! program would read those answers as typed input.

/// A status query the worker answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Query {
    /// Device status report (`ESC [ 5 n`); the answer is "OK" (`ESC [ 0 n`).
    Status,
    /// Cursor position report (`ESC [ 6 n`).
    CursorPosition,
}

impl Query {
    /// The terminal's answer, given the cursor's zero-based `(row, col)`.
    pub fn reply(self, cursor: (u16, u16)) -> Vec<u8> {
        match self {
            Query::Status => b"\x1b[0n".to_vec(),
            Query::CursorPosition => {
                format!("\x1b[{};{}R", cursor.0 + 1, cursor.1 + 1).into_bytes()
            }
        }
    }
}

/// One piece of output, in order: bytes that are not a query, or a query.
#[derive(Debug, PartialEq, Eq)]
pub enum Piece<'a> {
    Output(&'a [u8]),
    Query(Query),
}

const ESC: u8 = 0x1b;
/// Every query is `ESC [ <digit> n`.
const QUERY_LEN: usize = 4;

/// Finds queries in an output stream that arrives in chunks: a query split
/// across two chunks is still found, because a trailing prefix of one
/// (`ESC`, `ESC [`, `ESC [ 6`) is held back until the next chunk shows whether
/// it completes. Held bytes cannot render anything on their own (a terminal
/// waits for the rest of an escape sequence too), so holding them back does
/// not change what is shown.
#[derive(Debug, Default)]
pub struct QueryScanner {
    held: Vec<u8>,
}

enum Match {
    Full(Query),
    /// The rest of the data is a strict prefix of a query.
    Prefix,
    No,
}

/// Whether `data`, which starts with ESC, starts with a query.
fn match_query(data: &[u8]) -> Match {
    let mut digit = None;
    for (index, &byte) in data.iter().take(QUERY_LEN).enumerate() {
        let ok = match index {
            0 => byte == ESC,
            1 => byte == b'[',
            2 => {
                digit = Some(byte);
                byte == b'5' || byte == b'6'
            }
            _ => byte == b'n',
        };
        if !ok {
            return Match::No;
        }
    }
    if data.len() < QUERY_LEN {
        return Match::Prefix;
    }
    Match::Full(if digit == Some(b'5') {
        Query::Status
    } else {
        Query::CursorPosition
    })
}

impl QueryScanner {
    /// Split the next chunk of output into pieces, in order. Output pieces
    /// are never empty.
    pub fn feed(&mut self, chunk: &[u8], mut on: impl FnMut(Piece<'_>)) {
        let joined;
        let data: &[u8] = if self.held.is_empty() {
            chunk
        } else {
            let mut buf = std::mem::take(&mut self.held);
            buf.extend_from_slice(chunk);
            joined = buf;
            &joined
        };
        let mut output_start = 0;
        let mut index = 0;
        while let Some(offset) = data[index..].iter().position(|&b| b == ESC) {
            let at = index + offset;
            match match_query(&data[at..]) {
                Match::Full(query) => {
                    if at > output_start {
                        on(Piece::Output(&data[output_start..at]));
                    }
                    on(Piece::Query(query));
                    index = at + QUERY_LEN;
                    output_start = index;
                }
                Match::Prefix => {
                    if at > output_start {
                        on(Piece::Output(&data[output_start..at]));
                    }
                    self.held = data[at..].to_vec();
                    return;
                }
                Match::No => index = at + 1,
            }
        }
        if data.len() > output_start {
            on(Piece::Output(&data[output_start..]));
        }
    }

    /// The next chunk of output without its queries.
    pub fn strip(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(chunk.len() + self.held.len());
        self.feed(chunk, |piece| {
            if let Piece::Output(bytes) = piece {
                out.extend_from_slice(bytes);
            }
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    enum Owned {
        Output(Vec<u8>),
        Query(Query),
    }

    fn feed_all(chunks: &[&[u8]]) -> Vec<Owned> {
        let mut scanner = QueryScanner::default();
        let mut pieces = Vec::new();
        for chunk in chunks {
            scanner.feed(chunk, |piece| {
                pieces.push(match piece {
                    Piece::Output(bytes) => Owned::Output(bytes.to_vec()),
                    Piece::Query(query) => Owned::Query(query),
                })
            });
        }
        pieces
    }

    fn out(bytes: &[u8]) -> Owned {
        Owned::Output(bytes.to_vec())
    }

    #[test]
    fn finds_queries_between_output() {
        assert_eq!(
            feed_all(&[b"a\x1b[6nb\x1b[5n\x1b[6n"]),
            vec![
                out(b"a"),
                Owned::Query(Query::CursorPosition),
                out(b"b"),
                Owned::Query(Query::Status),
                Owned::Query(Query::CursorPosition),
            ]
        );
    }

    #[test]
    fn finds_a_query_split_across_chunks() {
        for split in 1..4 {
            let query = b"\x1b[6n";
            let (first, second) = query.split_at(split);
            let first = [b"x".as_slice(), first].concat();
            let second = [second, b"y".as_slice()].concat();
            assert_eq!(
                feed_all(&[&first, &second]),
                vec![out(b"x"), Owned::Query(Query::CursorPosition), out(b"y")],
                "split at {split}"
            );
        }
        assert_eq!(
            feed_all(&[b"\x1b", b"[", b"5", b"n"]),
            vec![Owned::Query(Query::Status)]
        );
    }

    #[test]
    fn leaves_other_escape_sequences_alone() {
        // Colors, a cursor move, DSR with other parameters, and the answer
        // format itself are output.
        let data = b"\x1b[31mred\x1b[0m\x1b[6;1H\x1b[16n\x1b[?6n\x1b[1;1R\x1b\x1b[6n";
        assert_eq!(
            feed_all(&[data]),
            vec![
                out(b"\x1b[31mred\x1b[0m\x1b[6;1H\x1b[16n\x1b[?6n\x1b[1;1R\x1b"),
                Owned::Query(Query::CursorPosition),
            ]
        );
    }

    #[test]
    fn a_held_prefix_that_does_not_complete_is_output() {
        assert_eq!(
            feed_all(&[b"a\x1b[", b"31mb"]),
            vec![out(b"a"), out(b"\x1b[31mb")]
        );
        // A held ESC followed by a query.
        assert_eq!(
            feed_all(&[b"\x1b", b"\x1b[6n"]),
            vec![out(b"\x1b"), Owned::Query(Query::CursorPosition)]
        );
    }

    #[test]
    fn strip_removes_queries_and_holds_a_trailing_prefix() {
        let mut scanner = QueryScanner::default();
        // The trailing `ESC [` is held back until the next chunk.
        assert_eq!(scanner.strip(b"hi\x1b[6nthere\x1b["), b"hithere");
        assert_eq!(scanner.strip(b"6n!"), b"!");
        assert_eq!(scanner.strip(b"\x1b["), b"");
        assert_eq!(scanner.strip(b"1m"), b"\x1b[1m");
    }

    #[test]
    fn replies() {
        assert_eq!(Query::Status.reply((3, 4)), b"\x1b[0n");
        assert_eq!(Query::CursorPosition.reply((0, 0)), b"\x1b[1;1R");
        assert_eq!(Query::CursorPosition.reply((23, 79)), b"\x1b[24;80R");
    }
}
