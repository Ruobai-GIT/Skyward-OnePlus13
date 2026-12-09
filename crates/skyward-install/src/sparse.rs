//! Android sparse transport, kept separate from the image's content and
//! target partition. The plan validates the whole encoded layout before a
//! caller opens any target; its reader exposes the expanded bytes.

use anyhow::{bail, ensure, Context, Result};
use flate2::Crc;
use std::io::{self, Read, Seek, SeekFrom};

pub(crate) const MAGIC: &[u8] = &[0x3a, 0xff, 0x26, 0xed];
const HEADER: u64 = 28;
const CHUNK_HEADER: u64 = 12;
const MAX_CHUNKS: u32 = 65_536;
const MAX_BLOCK: u32 = 64 << 20;

#[derive(Debug)]
pub(crate) struct Plan {
    pub(crate) size: u64,
    pub(crate) segments: Vec<Segment>,
}

#[derive(Debug)]
pub(crate) struct Segment {
    pub(crate) at: u64,
    pub(crate) len: u64,
    pub(crate) source: Source,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Source {
    Raw(u64),
    Fill([u8; 4]),
    /// These bytes contribute zeros to the sparse CRC but are not written.
    Skip,
}

impl Plan {
    pub(crate) fn parse<R: Read + Seek>(input: &mut R) -> Result<Self> {
        Self::parse_checked(input, &mut || Ok(()))
    }

    pub(crate) fn parse_checked<R: Read + Seek>(input: &mut R, checkpoint: &mut dyn FnMut() -> Result<()>) -> Result<Self> {
        checkpoint()?;
        let encoded = input.seek(SeekFrom::End(0)).context("find the sparse image's encoded size")?;
        input.seek(SeekFrom::Start(0)).context("rewind the sparse image")?;
        let mut header = [0u8; HEADER as usize];
        input.read_exact(&mut header).context("read the sparse image header")?;
        ensure!(header.starts_with(MAGIC), "not an Android sparse image");
        let major = u16_at(&header, 4);
        let minor = u16_at(&header, 6);
        ensure!(major == 1 && minor == 0, "sparse version {major}.{minor}, expected 1.0");
        let header_size = u64::from(u16_at(&header, 8));
        let chunk_header = u64::from(u16_at(&header, 10));
        ensure!(header_size >= HEADER && chunk_header >= CHUNK_HEADER, "short sparse file or chunk header");
        let block = u32_at(&header, 12);
        ensure!(block != 0 && block.is_multiple_of(4) && block <= MAX_BLOCK, "invalid sparse block size {block}");
        let blocks = u32_at(&header, 16);
        let chunks = u32_at(&header, 20);
        ensure!(blocks != 0 && chunks != 0, "empty sparse image");
        ensure!(chunks <= MAX_CHUNKS, "sparse image has {chunks} chunks, more than the {MAX_CHUNKS} limit");
        let size = u64::from(blocks).checked_mul(u64::from(block)).context("sparse expanded size overflow")?;
        let minimum = u64::from(chunks).checked_mul(chunk_header).and_then(|n| header_size.checked_add(n)).context("sparse header size overflow")?;
        ensure!(minimum <= encoded, "sparse chunk headers exceed the encoded image");
        let mut at = 0u64;
        let mut input_at = header_size;
        let mut segments = Vec::new();
        let mut crc = Crc::new();
        let mut buf = vec![0u8; 1 << 20];
        for index in 0..chunks {
            checkpoint()?;
            input.seek(SeekFrom::Start(input_at)).with_context(|| format!("seek to sparse chunk {index}"))?;
            let mut chunk = [0u8; CHUNK_HEADER as usize];
            input.read_exact(&mut chunk).with_context(|| format!("read sparse chunk {index}"))?;
            let kind = u16_at(&chunk, 0);
            let len = u64::from(u32_at(&chunk, 4)).checked_mul(u64::from(block)).context("sparse chunk expanded size overflow")?;
            let total = u64::from(u32_at(&chunk, 8));
            ensure!(total >= chunk_header, "sparse chunk {index} is shorter than its header");
            let end = input_at.checked_add(total).context("sparse encoded offset overflow")?;
            ensure!(end <= encoded, "sparse chunk {index} exceeds the encoded image");
            let output_end = at.checked_add(len).context("sparse expanded offset overflow")?;
            ensure!(output_end <= size, "sparse chunk {index} exceeds the expanded image");
            let payload = input_at.checked_add(chunk_header).context("sparse payload offset overflow")?;
            match kind {
                0xcac1 => {
                    ensure!(len != 0 && total - chunk_header == len, "sparse RAW chunk {index} has the wrong payload size");
                    input.seek(SeekFrom::Start(payload)).with_context(|| format!("seek to sparse RAW chunk {index}"))?;
                    let mut left = len;
                    while left != 0 {
                        checkpoint()?;
                        let n = left.min(buf.len() as u64) as usize;
                        input.read_exact(&mut buf[..n]).with_context(|| format!("validate sparse RAW chunk {index}"))?;
                        crc.update(&buf[..n]);
                        left -= n as u64;
                    }
                    segments.push(Segment { at, len, source: Source::Raw(payload) });
                }
                0xcac2 => {
                    ensure!(len != 0 && total - chunk_header == 4, "sparse FILL chunk {index} has the wrong payload size");
                    input.seek(SeekFrom::Start(payload))?;
                    let mut fill = [0u8; 4];
                    input.read_exact(&mut fill).with_context(|| format!("read sparse FILL chunk {index}"))?;
                    repeat_crc(&mut crc, fill, len);
                    segments.push(Segment { at, len, source: Source::Fill(fill) });
                }
                0xcac3 => {
                    ensure!(len != 0 && total == chunk_header, "sparse DONT_CARE chunk {index} has the wrong payload size");
                    repeat_crc(&mut crc, [0; 4], len);
                    segments.push(Segment { at, len, source: Source::Skip });
                }
                0xcac4 => {
                    ensure!(len == 0 && total - chunk_header == 4, "sparse CRC32 chunk {index} has the wrong size");
                    input.seek(SeekFrom::Start(payload))?;
                    let mut expected = [0u8; 4];
                    input.read_exact(&mut expected).with_context(|| format!("read sparse CRC32 chunk {index}"))?;
                    let expected = u32::from_le_bytes(expected);
                    ensure!(crc.sum() == expected, "sparse CRC32 mismatch at chunk {index}: expected {expected:08x}, got {:08x}", crc.sum());
                }
                other => bail!("unknown sparse chunk type {other:#06x} at {index}"),
            }
            at = output_end;
            input_at = end;
        }
        checkpoint()?;
        ensure!(at == size, "sparse chunks expand to {at} bytes, not the declared {size}");
        ensure!(input_at == encoded, "trailing bytes after the declared sparse chunks");
        let checksum = u32_at(&header, 24);
        ensure!(checksum == 0 || checksum == crc.sum(), "sparse image checksum mismatch: expected {checksum:08x}, got {:08x}", crc.sum());
        Ok(Self { size, segments })
    }

    pub(crate) fn reader<'a, R: Read + Seek>(&'a self, input: &'a mut R) -> Reader<'a, R> {
        Reader { plan: self, input, at: 0 }
    }
}

pub(crate) struct Reader<'a, R> {
    plan: &'a Plan,
    input: &'a mut R,
    at: u64,
}

impl<R: Read + Seek> Read for Reader<'_, R> {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        if into.is_empty() || self.at >= self.plan.size {
            return Ok(0);
        }
        let index = self.plan.segments.partition_point(|s| s.at + s.len <= self.at);
        let segment = self.plan.segments.get(index).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing sparse output range"))?;
        let within = self.at - segment.at;
        let n = (segment.len - within).min(into.len() as u64) as usize;
        match segment.source {
            Source::Raw(offset) => {
                self.input.seek(SeekFrom::Start(offset + within))?;
                self.input.read_exact(&mut into[..n])?;
            }
            Source::Fill(fill) => {
                for (index, byte) in into[..n].iter_mut().enumerate() {
                    *byte = fill[((within + index as u64) % 4) as usize];
                }
            }
            Source::Skip => into[..n].fill(0),
        }
        self.at += n as u64;
        Ok(n)
    }
}

impl<R: Read + Seek> Seek for Reader<'_, R> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let next = match from {
            SeekFrom::Start(at) => i128::from(at),
            SeekFrom::End(offset) => i128::from(self.plan.size) + i128::from(offset),
            SeekFrom::Current(offset) => i128::from(self.at) + i128::from(offset),
        };
        self.at = u64::try_from(next).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "sparse seek outside the u64 range"))?;
        Ok(self.at)
    }
}

/// CRC of a repeated four-byte word, in O(log length) without expanding a
/// multi-gigabyte FILL or DONT_CARE range in memory or scanning every zero.
fn repeat_crc(crc: &mut Crc, word: [u8; 4], len: u64) {
    let mut count = len / 4;
    let mut part = Crc::new();
    part.update(&word);
    while count != 0 {
        if count & 1 != 0 {
            crc.combine(&part);
        }
        count >>= 1;
        if count != 0 {
            let mut doubled = Crc::new();
            doubled.combine(&part);
            doubled.combine(&part);
            part = doubled;
        }
    }
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(bytes[at..at + 2].try_into().expect("fixed header field"))
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("fixed header field"))
}
