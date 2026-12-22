//! Streaming decoder for Apache Spark's `LZ4CompressionCodec` (`net.jpountz.lz4.LZ4BlockOutputStream`).
//!
//! Wire format per block (21-byte header):
//! - bytes 0..8  : magic `"LZ4Block"`
//! - byte  8     : token (`method = token & 0xF0`: `0x10` raw, `0x20` LZ4 block)
//! - bytes 9..13 : compressed length (u32 LE)
//! - bytes 13..17: decompressed length (u32 LE)
//! - bytes 17..21: xxhash32 checksum (u32 LE; currently not verified)
//! - Empty block (`compressed_len == 0 && decompressed_len == 0`) marks end of a member;
//!   matching Spark's `stopOnEmptyBlock=false`, decoding continues to handle concatenated streams
//!   until underlying EOF.

use std::io::{self, Read};

const MAGIC: &[u8; 8] = b"LZ4Block";
const HEADER_LEN: usize = 21;
const METHOD_RAW: u8 = 0x10;
const METHOD_LZ4: u8 = 0x20;
const MAX_BLOCK_BYTES: usize = 64 * 1024 * 1024; // 64 MiB safety cap

pub struct Lz4BlockReader<R: Read> {
    inner: R,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
}

impl<R: Read> Lz4BlockReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            buf: Vec::new(),
            pos: 0,
            eof: false,
        }
    }

    fn read_next_block(&mut self) -> io::Result<bool> {
        loop {
            let mut header = [0u8; HEADER_LEN];
            let mut first = [0u8; 1];
            match self.inner.read(&mut first)? {
                0 => {
                    self.eof = true;
                    return Ok(false);
                }
                _ => {
                    header[0] = first[0];
                    self.inner.read_exact(&mut header[1..])?;
                }
            }

            if &header[0..8] != MAGIC {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Invalid LZ4Block magic header (expected Spark/lz4-java 'LZ4Block')",
                ));
            }
            let method = header[8] & 0xF0;
            let compressed_len = u32::from_le_bytes(header[9..13].try_into().unwrap()) as usize;
            let decompressed_len = u32::from_le_bytes(header[13..17].try_into().unwrap()) as usize;

            if compressed_len == 0 && decompressed_len == 0 {
                // Spark uses `stopOnEmptyBlock=false` to support concatenated LZ4Block streams.
                continue;
            }
            if compressed_len > MAX_BLOCK_BYTES || decompressed_len > MAX_BLOCK_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "LZ4Block size exceeds 64 MiB safety cap (compressed={compressed_len}, decompressed={decompressed_len})"
                    ),
                ));
            }

            self.buf.clear();
            self.pos = 0;

            match method {
                METHOD_RAW => {
                    if compressed_len != decompressed_len {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "LZ4Block raw block length mismatch",
                        ));
                    }
                    self.buf.resize(decompressed_len, 0);
                    self.inner.read_exact(&mut self.buf)?;
                }
                METHOD_LZ4 => {
                    let mut compressed = vec![0u8; compressed_len];
                    self.inner.read_exact(&mut compressed)?;
                    self.buf = lz4_flex::block::decompress(&compressed, decompressed_len).map_err(
                        |e| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("LZ4Block decode error: {e}"),
                            )
                        },
                    )?;
                    if self.buf.len() != decompressed_len {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "LZ4Block decompressed length mismatch (expected {decompressed_len}, got {})",
                                self.buf.len()
                            ),
                        ));
                    }
                }
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("Unsupported LZ4Block compression method: 0x{other:02x}"),
                    ));
                }
            }
            return Ok(true);
        }
    }
}

impl<R: Read> Read for Lz4BlockReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.pos >= self.buf.len() {
            if self.eof || !self.read_next_block()? {
                return Ok(0);
            }
        }
        let avail = &self.buf[self.pos..];
        let n = avail.len().min(out.len());
        out[..n].copy_from_slice(&avail[..n]);
        self.pos += n;
        Ok(n)
    }
}

/// Encode bytes into Spark's `LZ4Block` stream format (internal test helper).
#[doc(hidden)]
pub fn encode_lz4_block(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let compressed = lz4_flex::block::compress(data);
    out.extend_from_slice(MAGIC);
    out.push(METHOD_LZ4);
    out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&compressed);
    // EOF block
    out.extend_from_slice(MAGIC);
    out.push(METHOD_RAW);
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out
}

/// Encode bytes as an uncompressed (`0x10`) `LZ4Block` stream (internal test helper).
#[doc(hidden)]
pub fn encode_lz4_raw_block(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.push(METHOD_RAW);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(data);
    out
}
