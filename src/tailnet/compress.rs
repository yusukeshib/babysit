//! Streaming zstd for the exec protocol's output frames.
//!
//! Each compressed byte stream (stdout, stderr) is one zstd stream that lives
//! as long as the connection. Every chunk is compressed and then flushed, so
//! the frame carrying it decodes to exactly that chunk at once: compression
//! never holds data back, and interactive output keeps its latency. The shared
//! history across chunks still lets repeated content compress well.

use std::io;
use zstd::stream::raw::{DParameter, Decoder, Encoder, InBuffer, Operation, OutBuffer};

/// The name a client lists in [`super::frame::ExecHeader::compress`].
pub const ZSTD: &str = "zstd";

/// zstd's default level: fast, and far ahead of the DERP relay's throughput.
const LEVEL: i32 = 3;

/// Growth step of the output buffers.
const CHUNK: usize = 16 * 1024;

/// Upper bound on what one frame may decompress to. The server compresses at
/// most one read (32 KiB) per frame; anything far beyond is a broken peer.
const MAX_DECOMPRESSED: usize = 16 << 20;

/// Largest zstd window (as a power of two) the decoder accepts: 8 MiB. A
/// frame header may declare up to 128 MiB (zstd's default limit), which the
/// decoder would allocate for each stream before producing any output; the
/// compressor's level uses a window of at most 2 MiB.
const WINDOW_LOG_MAX: u32 = 23;

pub struct Compressor(Encoder<'static>);

impl Compressor {
    pub fn new() -> io::Result<Self> {
        Encoder::new(LEVEL).map(Self)
    }

    /// Compress `data` and flush, so the result decodes completely on its own
    /// (given the earlier chunks of the same stream).
    pub fn compress(&mut self, data: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut input = InBuffer::around(data);
        loop {
            out.reserve(CHUNK);
            let pos = out.len();
            let mut output = OutBuffer::around_pos(&mut out, pos);
            if input.pos() < data.len() {
                self.0.run(&mut input, &mut output)?;
            } else if self.0.flush(&mut output)? == 0 {
                return Ok(out);
            }
        }
    }
}

pub struct Decompressor(Decoder<'static>);

impl Decompressor {
    pub fn new() -> io::Result<Self> {
        let mut decoder = Decoder::new()?;
        decoder.set_parameter(DParameter::WindowLogMax(WINDOW_LOG_MAX))?;
        Ok(Self(decoder))
    }

    /// Decompress one flushed chunk of the stream.
    pub fn decompress(&mut self, data: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut input = InBuffer::around(data);
        loop {
            out.reserve(CHUNK);
            let pos = out.len();
            let mut output = OutBuffer::around_pos(&mut out, pos);
            self.0.run(&mut input, &mut output)?;
            // With all input consumed and room left in the output, the
            // decoder has emitted everything it can.
            let drained = output.pos() < output.capacity();
            if input.pos() == data.len() && drained {
                return Ok(out);
            }
            if out.len() > MAX_DECOMPRESSED {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "compressed frame expands beyond the frame limit",
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(len: usize) -> Vec<u8> {
        // Compressible but not trivial: JSON-ish lines with a counter.
        let mut data = Vec::new();
        let mut i = 0u64;
        while data.len() < len {
            data.extend_from_slice(
                format!("{{\"id\":\"{i:08x}\",\"state\":\"running\",\"n\":{i}}}\n").as_bytes(),
            );
            i = i
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
        }
        data.truncate(len);
        data
    }

    #[test]
    fn each_chunk_decodes_completely_on_arrival() {
        let mut c = Compressor::new().unwrap();
        let mut d = Decompressor::new().unwrap();
        for chunk in [&b"a"[..], b"", b"line\n", &sample(32 * 1024), b"x\n"] {
            let packed = c.compress(chunk).unwrap();
            assert_eq!(d.decompress(&packed).unwrap(), chunk);
        }
    }

    #[test]
    fn large_stream_round_trips_and_shrinks() {
        let data = sample(3 << 20);
        let mut c = Compressor::new().unwrap();
        let mut d = Decompressor::new().unwrap();
        let mut wire = 0;
        let mut back = Vec::new();
        for chunk in data.chunks(32 * 1024) {
            let packed = c.compress(chunk).unwrap();
            assert!(packed.len() <= super::super::frame::MAX_PAYLOAD);
            wire += packed.len();
            back.extend(d.decompress(&packed).unwrap());
        }
        assert_eq!(back, data);
        assert!(wire < data.len() / 2, "{wire} of {}", data.len());
    }

    #[test]
    fn incompressible_chunks_stay_within_the_frame_limit() {
        let mut state = 0x9e3779b97f4a7c15u64;
        let noise: Vec<u8> = (0..32 * 1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        let mut c = Compressor::new().unwrap();
        let mut d = Decompressor::new().unwrap();
        let packed = c.compress(&noise).unwrap();
        assert!(packed.len() < noise.len() + 1024);
        assert_eq!(d.decompress(&packed).unwrap(), noise);
    }

    /// A zstd frame whose header declares a window of `2^window_log` bytes
    /// and holds one raw block with `a`.
    fn frame_with_window(window_log: u8) -> Vec<u8> {
        let exponent = window_log - 10;
        vec![
            0x28,
            0xb5,
            0x2f,
            0xfd,          // magic
            0x00,          // no single segment, checksum, dictionary or size
            exponent << 3, // window descriptor
            0x09,
            0x00,
            0x00, // last block, raw, 1 byte
            b'a',
        ]
    }

    #[test]
    fn a_frame_that_needs_a_large_window_is_refused() {
        let mut d = Decompressor::new().unwrap();
        assert_eq!(d.decompress(&frame_with_window(23)).unwrap(), b"a");
        let mut d = Decompressor::new().unwrap();
        assert!(d.decompress(&frame_with_window(27)).is_err());
    }

    #[test]
    fn garbage_is_an_error() {
        let mut d = Decompressor::new().unwrap();
        assert!(d.decompress(b"definitely not zstd").is_err());
    }
}
