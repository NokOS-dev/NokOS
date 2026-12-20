//! SPDY/3 header block compression (draft-mbelshe-httpbis-spdy-00
//! §2.6.10.1).
//!
//! Each direction of a connection is one zlib stream with a fixed
//! dictionary, sync-flushed after every header block. Go's writer
//! (spdystream) uses the dictionary, so reading needs it: flate2 cannot
//! preset one, so [`Inflater`] drives miniz_oxide's low-level decompressor
//! over a buffer that starts with the dictionary. Go's reader only uses the
//! dictionary when the zlib header asks for it, so [`Deflater`] does
//! without (#94, 3.2 spike).

use flate2::{Compress, Compression, FlushCompress};
use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::inflate_flags::{
    TINFL_FLAG_HAS_MORE_INPUT, TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
};
use miniz_oxide::inflate::core::{DecompressorOxide, decompress};

/// The SPDY/3 header dictionary (1423 bytes), as in moby/spdystream.
pub const DICTIONARY: &[u8] = b"\
\x00\x00\x00\x07options\x00\x00\x00\x04head\x00\x00\x00\x04post\x00\x00\x00\x03put\x00\x00\
\x00\x06delete\x00\x00\x00\x05trace\x00\x00\x00\x06accept\x00\x00\x00\x0eaccept-charset\x00\
\x00\x00\x0faccept-encoding\x00\x00\x00\x0faccept-language\x00\x00\x00\x0daccept-ranges\x00\
\x00\x00\x03age\x00\x00\x00\x05allow\x00\x00\x00\x0dauthorization\x00\x00\x00\x0dcache-contr\
ol\x00\x00\x00\x0aconnection\x00\x00\x00\x0ccontent-base\x00\x00\x00\x10content-encoding\x00\
\x00\x00\x10content-language\x00\x00\x00\x0econtent-length\x00\x00\x00\x10content-location\
\x00\x00\x00\x0bcontent-md5\x00\x00\x00\x0dcontent-range\x00\x00\x00\x0ccontent-type\x00\x00\
\x00\x04date\x00\x00\x00\x04etag\x00\x00\x00\x06expect\x00\x00\x00\x07expires\x00\x00\x00\
\x04from\x00\x00\x00\x04host\x00\x00\x00\x08if-match\x00\x00\x00\x11if-modified-since\x00\
\x00\x00\x0dif-none-match\x00\x00\x00\x08if-range\x00\x00\x00\x13if-unmodified-since\x00\x00\
\x00\x0dlast-modified\x00\x00\x00\x08location\x00\x00\x00\x0cmax-forwards\x00\x00\x00\x06pra\
gma\x00\x00\x00\x12proxy-authenticate\x00\x00\x00\x13proxy-authorization\x00\x00\x00\x05rang\
e\x00\x00\x00\x07referer\x00\x00\x00\x0bretry-after\x00\x00\x00\x06server\x00\x00\x00\x02te\
\x00\x00\x00\x07trailer\x00\x00\x00\x11transfer-encoding\x00\x00\x00\x07upgrade\x00\x00\x00\
\x0auser-agent\x00\x00\x00\x04vary\x00\x00\x00\x03via\x00\x00\x00\x07warning\x00\x00\x00\x10\
www-authenticate\x00\x00\x00\x06method\x00\x00\x00\x03get\x00\x00\x00\x06status\x00\x00\x00\
\x06200 OK\x00\x00\x00\x07version\x00\x00\x00\x08HTTP/1.1\x00\x00\x00\x03url\x00\x00\x00\x06\
public\x00\x00\x00\x0aset-cookie\x00\x00\x00\x0akeep-alive\x00\x00\x00\x06origin100101201202\
205206300302303304305306307402405406407408409410411412413414415416417502504505203 Non-Author\
itative Information204 No Content301 Moved Permanently400 Bad Request401 Unauthorized403 For\
bidden404 Not Found500 Internal Server Error501 Not Implemented503 Service UnavailableJan Fe\
b Mar Apr May Jun Jul Aug Sept Oct Nov Dec 00:00:00 Mon, Tue, Wed, Thu, Fri, Sat, Sun, GMTch\
unked,text/html,image/png,image/jpg,image/gif,application/xml,application/xhtml+xml,text/pla\
in,text/javascript,publicprivatemax-age=gzip,deflate,sdchcharset=utf-8charset=iso-8859-1,utf\
-,*,enq=0.";

/// History kept for back references (the deflate window).
const WINDOW: usize = 32 * 1024;
/// Largest header block accepted, inflated.
pub const MAX_BLOCK: usize = 64 * 1024;
/// Output room added per decompressor call.
const STEP: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ZlibError {
    #[error("bad zlib header")]
    Header,
    #[error("unknown zlib dictionary {0:#x}")]
    Dictionary(u32),
    #[error("header block larger than {MAX_BLOCK} bytes")]
    TooLarge,
    #[error("inflate: {0}")]
    Inflate(String),
    #[error("deflate: {0}")]
    Deflate(String),
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + u32::from(x)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

/// Inflates the peer's header blocks, one zlib stream per connection.
pub struct Inflater {
    state: Box<DecompressorOxide>,
    /// The zlib header as it arrives (2 bytes, 6 with a dictionary ID).
    header: Vec<u8>,
    header_done: bool,
    /// The dictionary, then everything inflated; trimmed to the window.
    history: Vec<u8>,
}

impl std::fmt::Debug for Inflater {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inflater")
            .field("header_done", &self.header_done)
            .field("history", &self.history.len())
            .finish_non_exhaustive()
    }
}

impl Default for Inflater {
    fn default() -> Self {
        Self::new()
    }
}

impl Inflater {
    pub fn new() -> Self {
        Self {
            state: Box::default(),
            header: Vec::new(),
            header_done: false,
            history: DICTIONARY.to_vec(),
        }
    }

    /// Takes zlib header bytes off `input`; whether the header is complete.
    fn header(&mut self, input: &mut &[u8]) -> Result<bool, ZlibError> {
        let mut need = 2;
        loop {
            while self.header.len() < need {
                let Some((&byte, rest)) = input.split_first() else {
                    return Ok(false);
                };
                self.header.push(byte);
                *input = rest;
            }
            let (cmf, flg) = (self.header[0], self.header[1]);
            if cmf & 0x0f != 8 || (u16::from(cmf) << 8 | u16::from(flg)) % 31 != 0 {
                return Err(ZlibError::Header);
            }
            if flg & 0x20 == 0 || need == 6 {
                break;
            }
            need = 6;
        }
        if let [_, _, a, b, c, d] = self.header[..] {
            let id = u32::from_be_bytes([a, b, c, d]);
            if id != adler32(DICTIONARY) {
                return Err(ZlibError::Dictionary(id));
            }
        }
        self.header_done = true;
        Ok(true)
    }

    /// Inflates one header block (it ends with a sync flush).
    pub fn block(&mut self, mut input: &[u8]) -> Result<Vec<u8>, ZlibError> {
        if !self.header_done && !self.header(&mut input)? {
            return Ok(Vec::new());
        }
        let start = self.history.len();
        loop {
            let pos = self.history.len();
            if pos - start > MAX_BLOCK {
                return Err(ZlibError::TooLarge);
            }
            self.history.resize(pos + STEP, 0);
            let (status, used, made) = decompress(
                &mut self.state,
                input,
                &mut self.history,
                pos,
                TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF | TINFL_FLAG_HAS_MORE_INPUT,
            );
            self.history.truncate(pos + made);
            input = input.get(used..).unwrap_or_default();
            match status {
                TINFLStatus::HasMoreOutput => {}
                TINFLStatus::NeedsMoreInput | TINFLStatus::Done if input.is_empty() => break,
                TINFLStatus::NeedsMoreInput if used > 0 || made > 0 => {}
                other => return Err(ZlibError::Inflate(format!("{other:?}"))),
            }
        }
        if self.history.len() - start > MAX_BLOCK {
            return Err(ZlibError::TooLarge);
        }
        let out = self.history[start..].to_vec();
        if self.history.len() > 4 * WINDOW {
            let cut = self.history.len() - WINDOW;
            self.history.drain(..cut);
        }
        Ok(out)
    }
}

/// Deflates our header blocks, one zlib stream per connection.
#[derive(Debug)]
pub struct Deflater(Compress);

impl Default for Deflater {
    fn default() -> Self {
        Self::new()
    }
}

impl Deflater {
    pub fn new() -> Self {
        Self(Compress::new(Compression::default(), true))
    }

    pub fn block(&mut self, plain: &[u8]) -> Result<Vec<u8>, ZlibError> {
        let mut out = Vec::with_capacity(plain.len() + 64);
        let mut input = plain;
        loop {
            let before = self.0.total_in();
            out.reserve(256);
            self.0
                .compress_vec(input, &mut out, FlushCompress::Sync)
                .map_err(|e| ZlibError::Deflate(e.to_string()))?;
            let taken = usize::try_from(self.0.total_in() - before).unwrap_or(usize::MAX);
            input = input.get(taken..).unwrap_or_default();
            // Done when all input is taken and the flush fit in the buffer.
            if input.is_empty() && out.len() < out.capacity() {
                return Ok(out);
            }
        }
    }
}

#[cfg(test)]
#[path = "zlib_tests.rs"]
mod tests;
