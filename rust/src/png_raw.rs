//! Raw 16-bit PNG decoding for Stealth PNG Info extraction.
//!
//! Pillow reduces 16-bit PNGs to 8-bit, so the low bytes of a 16-bit sample are
//! only reachable with a dedicated decoder. This is a port of the Python
//! implementation's `png_16bit_pixels()` with the same limits (design spec
//! §1.7, §3.2 `png_raw.rs`).
//!
//! The 16-bit scan is the expensive half of Stealth extraction, so decoding can
//! stop after a given number of rows (`png_16bit_rows`). The Stealth payload
//! header lives at the start of the bit stream (column-major), so a file
//! without a payload only needs the first few rows undecoded — this is what
//! keeps the negative case cheap (design spec §4.2, `stealth_max_pixels`).

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use crate::interrupt::Interrupt;

pub const MAX_PNG_BYTES: usize = 512 * 1024 * 1024;
pub const MAX_SIDE: u32 = 16384;

pub struct Raw16 {
    pub data: Vec<u8>,
    pub width: usize,
    pub height: usize,
    pub channels: usize,
    /// Number of decoded (unfiltered) rows; never larger than `height`.
    pub rows: usize,
}

impl Raw16 {
    #[inline]
    pub fn sample(&self, x: usize, y: usize, channel: usize) -> u8 {
        if y >= self.rows || x >= self.width || channel >= self.channels {
            return 0;
        }
        let stride = self.width * self.channels * 2 + 1;
        let index = y * stride + 1 + x * self.channels * 2 + channel * 2 + 1;
        self.data.get(index).copied().unwrap_or(0)
    }
}

fn be_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// Decodes at least the first `rows` rows (all rows when `rows >= height`).
pub fn png_16bit_rows(path: &Path, rows: usize, interrupt: &Interrupt) -> Option<Raw16> {
    decode(path, rows, false, interrupt)
}

pub fn png_16bit_pixels(path: &Path, header_only: bool, interrupt: &Interrupt) -> Option<Raw16> {
    let rows = if header_only { 152 } else { usize::MAX };
    decode(path, rows, header_only, interrupt)
}

/// Streams the IDAT payload to the inflater chunk by chunk.
///
/// Only the bytes the inflater asks for are read, so a negative Stealth scan
/// (or one that stops after a few rows) never loads the whole compressed
/// stream, even for a huge 16-bit PNG (design spec §3.2/§4.2).
struct IdatReader<'a, R: Read + Seek> {
    stream: &'a mut R,
    remaining: usize,
    finished: bool,
    saw_idat: bool,
}

impl<R: Read + Seek> IdatReader<'_, R> {
    fn skip(&mut self, count: usize) -> std::io::Result<()> {
        self.stream
            .seek(SeekFrom::Current(count as i64))
            .map(|_| ())
    }
}

impl<R: Read + Seek> Read for IdatReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.remaining > 0 {
                let take = buf.len().min(self.remaining);
                let read = self.stream.read(&mut buf[..take])?;
                if read == 0 {
                    self.finished = true;
                    return Ok(0);
                }
                self.remaining -= read;
                if self.remaining == 0 {
                    self.skip(4)?; // CRC
                }
                return Ok(read);
            }
            if self.finished {
                return Ok(0);
            }
            let mut header = [0u8; 8];
            if self.stream.read_exact(&mut header).is_err() {
                self.finished = true;
                return Ok(0);
            }
            let length = be_u32(&header[..4]) as usize;
            match &header[4..8] {
                b"IDAT" => {
                    if length > MAX_PNG_BYTES {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "IDAT が大きすぎます",
                        ));
                    }
                    self.saw_idat = true;
                    self.remaining = length;
                    if length == 0 {
                        self.skip(4)?;
                    }
                }
                b"IEND" => {
                    self.finished = true;
                    return Ok(0);
                }
                _ => self.skip(length + 4)?,
            }
        }
    }
}

fn decode(
    path: &Path,
    row_limit: usize,
    header_only: bool,
    interrupt: &Interrupt,
) -> Option<Raw16> {
    let file = File::open(path).ok()?;
    let mut stream = BufReader::with_capacity(64 * 1024, file);
    let mut header = [0u8; 33];
    stream.read_exact(&mut header).ok()?;
    if header[..8] != [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]
        || header[8..16] != [0, 0, 0, 13, b'I', b'H', b'D', b'R']
    {
        return None;
    }
    let width = be_u32(&header[16..20]) as usize;
    let height = be_u32(&header[20..24]) as usize;
    let depth = header[24];
    let color = header[25];
    let compression = header[26];
    let filtering = header[27];
    let interlace = header[28];
    let channels = match color {
        2 => 3usize,
        4 => 2,
        6 => 4,
        _ => return None,
    };
    if depth != 16
        || compression != 0
        || filtering != 0
        || interlace != 0
        || width == 0
        || width > MAX_SIDE as usize
        || height == 0
        || height > MAX_SIDE as usize
    {
        return None;
    }
    let stride = width * channels * 2;
    let expected = (stride + 1).checked_mul(height)?;
    if expected > MAX_PNG_BYTES {
        return None;
    }
    let rows = row_limit.clamp(1, height);
    let needed = (stride + 1).checked_mul(rows)?;

    // Inflate only as far as the requested rows; the compressed stream is read
    // through `IdatReader`, so the whole IDAT is never buffered.
    let mut decoded: Vec<u8> = Vec::with_capacity(needed + 1);
    let mut idat = IdatReader {
        stream: &mut stream,
        remaining: 0,
        finished: false,
        saw_idat: false,
    };
    {
        use flate2::read::ZlibDecoder;
        let mut decoder = ZlibDecoder::new(&mut idat);
        let mut buffer = vec![0u8; 64 * 1024];
        while decoded.len() < needed {
            if interrupt.requested() {
                return None;
            }
            match decoder.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    decoded.extend_from_slice(&buffer[..count]);
                    if decoded.len() > expected {
                        return None;
                    }
                }
                Err(_) => return None,
            }
        }
    }
    if !idat.saw_idat || decoded.len() < needed {
        return None;
    }
    decoded.truncate(needed);

    let bpp = channels * 2;
    let columns = if header_only {
        width.min(152_usize.div_ceil(height))
    } else {
        width
    };
    for y in 0..rows {
        if interrupt.requested() {
            return None;
        }
        let row = y * (stride + 1);
        let method = decoded[row];
        if method > 4 {
            return None;
        }
        if method == 0 {
            continue;
        }
        for x in 0..columns * bpp {
            let i = row + 1 + x;
            let left = if x >= bpp { decoded[i - bpp] } else { 0 };
            let above = if y > 0 { decoded[i - stride - 1] } else { 0 };
            let upper_left = if y > 0 && x >= bpp {
                decoded[i - stride - 1 - bpp]
            } else {
                0
            };
            let predictor = match method {
                1 => left,
                2 => above,
                3 => ((left as u16 + above as u16) / 2) as u8,
                _ => {
                    let p = left as i32 + above as i32 - upper_left as i32;
                    let dl = (p - left as i32).abs();
                    let da = (p - above as i32).abs();
                    let du = (p - upper_left as i32).abs();
                    if dl <= da && dl <= du {
                        left
                    } else if da <= du {
                        above
                    } else {
                        upper_left
                    }
                }
            };
            decoded[i] = decoded[i].wrapping_add(predictor);
        }
    }

    Some(Raw16 {
        data: decoded,
        width,
        height,
        channels,
        rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_returns_zero_outside_the_decoded_area() {
        // stride = width * channels * 2 + 1 = 17; the filter byte is at 0, the
        // low byte of channel 0 of the first pixel at index 2, channel 3 at 8.
        let mut data = vec![0u8; 17 * 2];
        data[2] = 10;
        data[8] = 40;
        data[16] = 80;
        let raw = Raw16 {
            data,
            width: 2,
            height: 2,
            channels: 4,
            rows: 1,
        };
        assert_eq!(raw.sample(0, 0, 0), 10);
        assert_eq!(raw.sample(0, 0, 3), 40);
        assert_eq!(raw.sample(1, 0, 3), 80);
        // Beyond the decoded rows, the width or the channel count.
        assert_eq!(raw.sample(0, 1, 0), 0);
        assert_eq!(raw.sample(2, 0, 0), 0);
        assert_eq!(raw.sample(0, 0, 4), 0);
    }

    #[test]
    fn idat_reader_streams_without_buffering_the_whole_chunk() {
        let mut data = Vec::new();
        data.extend_from_slice(&1_000_000u32.to_be_bytes());
        data.extend_from_slice(b"IDAT");
        data.extend(std::iter::repeat(7u8).take(1_000_000));
        data.extend_from_slice(&[0u8; 4]); // CRC
        let mut cursor = std::io::Cursor::new(data);
        let mut reader = IdatReader {
            stream: &mut cursor,
            remaining: 0,
            finished: false,
            saw_idat: false,
        };
        let mut buffer = [0u8; 16];
        assert_eq!(reader.read(&mut buffer).unwrap(), 16);
        assert_eq!(&buffer, &[7u8; 16]);
        assert!(
            reader.remaining > 900_000,
            "the rest of the chunk must stay unread"
        );
        assert!(
            cursor.position() < 100,
            "the reader must not consume the whole chunk: {}",
            cursor.position()
        );
    }
}
