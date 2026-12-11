//! Framing for the end-to-end exec protocol between the `__tailnet-exec`
//! helper and the remote `babysit serve`.
//!
//! After a single JSON header line ([`ExecHeader`]), both directions carry
//! frames of `[type u8][len u32 BE][payload]`.
//!
//! Compression is negotiated without a version bump: a client that can decode
//! zstd lists it in [`ExecHeader::compress`] (older servers ignore the unknown
//! field), and only then does the server send stdout and stderr as
//! [`STDOUT_ZSTD`] and [`STDERR_ZSTD`] frames instead of [`STDOUT`] and
//! [`STDERR`]. An older client never asks, so it never sees the new types.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL_VERSION: u32 = 1;

/// Client -> server: bytes for the remote command's stdin.
pub const STDIN: u8 = 1;
/// Client -> server: the local stdin reached EOF.
pub const STDIN_EOF: u8 = 2;
/// Either direction: keepalive.
pub const PING: u8 = 3;
/// Server -> client: bytes from the remote command's stdout.
pub const STDOUT: u8 = 10;
/// Server -> client: bytes from the remote command's stderr.
pub const STDERR: u8 = 11;
/// Server -> client: the remote command exited (payload: i32 BE exit code).
pub const EXIT: u8 = 12;
/// Server -> client: the request was refused or failed (payload: UTF-8).
pub const ERROR: u8 = 13;
/// Server -> client, only after the client listed `zstd`: the next flushed
/// chunk of the zstd stream that carries the remote command's stdout.
pub const STDOUT_ZSTD: u8 = 14;
/// Like [`STDOUT_ZSTD`], for stderr (a separate zstd stream).
pub const STDERR_ZSTD: u8 = 15;

/// Upper bound on one frame's payload; anything larger is a protocol error.
pub const MAX_PAYLOAD: usize = 1 << 20;

/// The first line the client sends: what to run on the remote host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecHeader {
    pub version: u32,
    /// Arguments for the remote `babysit` (without the program name).
    pub args: Vec<String>,
    /// The client's `$TERM`, forwarded like ssh does.
    #[serde(default)]
    pub term: Option<String>,
    /// Compression the client can decode for output frames (`"zstd"`).
    /// Omitted when empty, so the header stays byte-identical for peers that
    /// predate it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compress: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn new(kind: u8, payload: impl Into<Vec<u8>>) -> Self {
        Self {
            kind,
            payload: payload.into(),
        }
    }

    pub fn exit(code: i32) -> Self {
        Self::new(EXIT, code.to_be_bytes().to_vec())
    }

    pub fn exit_code(&self) -> Option<i32> {
        (self.kind == EXIT)
            .then(|| {
                self.payload
                    .as_slice()
                    .try_into()
                    .ok()
                    .map(i32::from_be_bytes)
            })
            .flatten()
    }
}

pub async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, frame: &Frame) -> Result<()> {
    if frame.payload.len() > MAX_PAYLOAD {
        bail!("frame payload too large: {} bytes", frame.payload.len());
    }
    let mut buf = Vec::with_capacity(5 + frame.payload.len());
    buf.push(frame.kind);
    buf.extend_from_slice(&(frame.payload.len() as u32).to_be_bytes());
    buf.extend_from_slice(&frame.payload);
    writer.write_all(&buf).await?;
    writer.flush().await?;
    Ok(())
}

/// Read one frame. `Ok(None)` means the stream ended cleanly between frames.
pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<Frame>> {
    let mut kind = [0u8; 1];
    if reader.read(&mut kind).await? == 0 {
        return Ok(None);
    }
    let mut len = [0u8; 4];
    reader.read_exact(&mut len).await?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_PAYLOAD {
        bail!("frame payload too large: {len} bytes");
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    Ok(Some(Frame {
        kind: kind[0],
        payload,
    }))
}

/// Read one `\n`-terminated line byte by byte, so nothing past it is consumed
/// (the rest of the stream is frames or a raw relay). Bounded to 1 MiB.
pub async fn read_line<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<String>> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        if reader.read(&mut byte).await? == 0 {
            if line.is_empty() {
                return Ok(None);
            }
            bail!("connection closed mid-line");
        }
        if byte[0] == b'\n' {
            return Ok(Some(String::from_utf8(line)?));
        }
        line.push(byte[0]);
        if line.len() > MAX_PAYLOAD {
            bail!("line too long");
        }
    }
}

pub async fn write_line<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frames_round_trip_and_clean_eof_is_none() {
        let (mut a, mut b) = tokio::io::duplex(64);
        write_frame(&mut a, &Frame::new(STDOUT, b"hello".to_vec()))
            .await
            .unwrap();
        write_frame(&mut a, &Frame::exit(-3)).await.unwrap();
        write_frame(&mut a, &Frame::new(PING, Vec::new()))
            .await
            .unwrap();
        drop(a);
        let first = read_frame(&mut b).await.unwrap().unwrap();
        assert_eq!(first, Frame::new(STDOUT, b"hello".to_vec()));
        assert_eq!(
            read_frame(&mut b).await.unwrap().unwrap().exit_code(),
            Some(-3)
        );
        assert_eq!(read_frame(&mut b).await.unwrap().unwrap().kind, PING);
        assert!(read_frame(&mut b).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn oversized_and_truncated_frames_are_errors() {
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&[STDOUT, 0xff, 0xff, 0xff, 0xff])
            .await
            .unwrap();
        assert!(read_frame(&mut b).await.is_err());

        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&[STDOUT, 0, 0, 0, 9, b'x']).await.unwrap();
        drop(a);
        assert!(read_frame(&mut b).await.is_err());
    }

    #[tokio::test]
    async fn read_line_stops_at_newline() {
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(b"{\"a\":1}\nrest").await.unwrap();
        drop(a);
        assert_eq!(read_line(&mut b).await.unwrap().unwrap(), "{\"a\":1}");
        let mut rest = String::new();
        b.read_to_string(&mut rest).await.unwrap();
        assert_eq!(rest, "rest");
    }
}
