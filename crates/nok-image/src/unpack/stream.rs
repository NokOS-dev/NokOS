//! The uncompressed tar stream of a layer blob (#73 decisions 2 and 4):
//! gzip (`flate2`, pure Rust) or zstd (`ruzstd`) decoded, cut off past a
//! size limit before anything reaches the disk, and hashed for the diff_id.

use std::io::{self, BufRead, BufReader, Read};

use flate2::bufread::MultiGzDecoder;
use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};

use crate::digest::{Algorithm, Digest, Hasher};
use crate::manifest::Compression;

/// Most bytes one layer may unpack to (a decompression bomb past this).
pub const MAX_UNPACKED: u64 = 64 << 30;

/// The tar stream inside `blob`.
pub fn decode<'a, R: Read + 'a>(compression: Compression, blob: R) -> Box<dyn Read + 'a> {
    let blob = BufReader::with_capacity(64 << 10, blob);
    match compression {
        Compression::None => Box::new(blob),
        // Several gzip members one after another are one stream, as in Go.
        Compression::Gzip => Box::new(MultiGzDecoder::new(blob)),
        Compression::Zstd => Box::new(Zstd {
            source: blob,
            frame: FrameDecoder::new(),
            in_frame: false,
        }),
    }
}

/// zstd frames one after another, skippable frames skipped. The window of
/// a frame is limited to ruzstd's default (128 MiB), which bounds memory.
struct Zstd<R> {
    source: R,
    frame: FrameDecoder,
    in_frame: bool,
}

impl<R: BufRead> Read for Zstd<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.in_frame {
                while self.frame.can_collect() == 0 && !self.frame.is_finished() {
                    self.frame
                        .decode_blocks(&mut self.source, BlockDecodingStrategy::UptoBlocks(1))
                        .map_err(io::Error::other)?;
                }
                let n = self.frame.read(buf)?;
                if n > 0 {
                    return Ok(n);
                }
                self.in_frame = false;
                continue;
            }
            if self.source.fill_buf()?.is_empty() {
                return Ok(0);
            }
            match self.frame.init(&mut self.source) {
                Ok(()) => self.in_frame = true,
                Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame {
                    length,
                    ..
                })) => {
                    let length = u64::from(length);
                    let skipped = io::copy(&mut (&mut self.source).take(length), &mut io::sink())?;
                    if skipped != length {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "zstd skippable frame cut short",
                        ));
                    }
                }
                Err(e) => return Err(io::Error::other(e)),
            }
        }
    }
}

/// A layer that unpacks to more than its limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the layer unpacks to more than {0} bytes")]
pub struct TooBig(pub u64);

/// Counts and hashes the bytes read; fails past `max`.
#[derive(Debug)]
pub struct Measured<R> {
    inner: R,
    hasher: Hasher,
    read: u64,
    max: u64,
}

impl<R: Read> Measured<R> {
    pub fn new(inner: R, max: u64) -> Self {
        Self {
            inner,
            hasher: Hasher::new(Algorithm::Sha256),
            read: 0,
            max,
        }
    }

    /// Reads what is left (a tar ends with padding the archive reader does
    /// not need, but the diff_id covers it) and returns the digest and size
    /// of the whole stream.
    pub fn finish(mut self) -> io::Result<(Digest, u64)> {
        io::copy(&mut self, &mut io::sink())?;
        Ok((self.hasher.finish(), self.read))
    }
}

impl<R: Read> Read for Measured<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        if self.read > self.max {
            return Err(io::Error::other(TooBig(self.max)));
        }
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn all(compression: Compression, blob: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        decode(compression, blob).read_to_end(&mut out)?;
        Ok(out)
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn gzip_members_follow_each_other() {
        let mut blob = gzip(b"first ");
        blob.extend(gzip(b"second"));
        assert_eq!(all(Compression::Gzip, &blob).unwrap(), b"first second");
        assert!(all(Compression::Gzip, b"not gzip").is_err());
        assert_eq!(all(Compression::None, b"plain").unwrap(), b"plain");
    }

    #[test]
    fn zstd_frames_and_skippable_frames() {
        let one = ruzstd::encoding::compress_to_vec(
            &b"zstd "[..],
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        let two = ruzstd::encoding::compress_to_vec(
            &b"frames"[..],
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        let mut blob = one.clone();
        blob.extend(0x184D_2A50u32.to_le_bytes());
        blob.extend(3u32.to_le_bytes());
        blob.extend(b"xyz");
        blob.extend(two);
        assert_eq!(all(Compression::Zstd, &blob).unwrap(), b"zstd frames");
        assert!(all(Compression::Zstd, &one[..one.len() - 2]).is_err());
        assert!(all(Compression::Zstd, b"not zstd").is_err());
    }

    #[test]
    fn measured_hashes_everything_and_stops_past_the_limit() {
        let mut m = Measured::new(&b"0123456789"[..], 10);
        let mut first = [0u8; 4];
        m.read_exact(&mut first).unwrap();
        let (digest, size) = m.finish().unwrap();
        assert_eq!(size, 10);
        assert_eq!(digest, Digest::of(Algorithm::Sha256, b"0123456789"));

        let bomb = gzip(&vec![0u8; 1 << 20]);
        let mut m = Measured::new(decode(Compression::Gzip, &bomb[..]), 1000);
        let err = io::copy(&mut m, &mut io::sink()).unwrap_err();
        assert!(err.get_ref().is_some_and(|e| e.is::<TooBig>()), "{err}");
    }
}
