//! SPDY/3 header block compression (RFC draft-mbelshe-httpbis-spdy-00 §2.6.10.1).
//!
//! Each direction of a connection is one zlib stream, sync-flushed after every
//! header block, with a fixed dictionary. Go's writer (spdystream) uses the
//! dictionary, so reading needs it. Go's reader only uses the dictionary when
//! the zlib header asks for it (FDICT), so our writer does without.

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

/// History kept for back references (deflate window is 32 KiB).
const WINDOW: usize = 32 * 1024;
/// Largest header block we accept, decompressed.
pub const MAX_BLOCK: usize = 64 * 1024;

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + u32::from(x)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

/// Reads the peer's header blocks.
pub struct Inflater {
    state: Box<DecompressorOxide>,
    header: Vec<u8>,
    header_done: bool,
    /// Dictionary, then everything decompressed; trimmed to the last window.
    history: Vec<u8>,
}

impl Inflater {
    pub fn new() -> Self {
        Inflater {
            state: Box::new(DecompressorOxide::new()),
            header: Vec::new(),
            header_done: false,
            history: DICTIONARY.to_vec(),
        }
    }

    /// Decompresses one header block (it ends with a sync flush).
    pub fn block(&mut self, mut input: &[u8]) -> Result<Vec<u8>, String> {
        if !self.header_done {
            while self.header.len() < 2 && !input.is_empty() {
                self.header.push(input[0]);
                input = &input[1..];
            }
            if self.header.len() < 2 {
                return Ok(Vec::new());
            }
            let (cmf, flg) = (self.header[0], self.header[1]);
            if cmf & 0x0f != 8 || (u16::from(cmf) << 8 | u16::from(flg)) % 31 != 0 {
                return Err("bad zlib header".into());
            }
            let need = if flg & 0x20 != 0 { 6 } else { 2 };
            while self.header.len() < need && !input.is_empty() {
                self.header.push(input[0]);
                input = &input[1..];
            }
            if self.header.len() < need {
                return Ok(Vec::new());
            }
            if need == 6 {
                let id = u32::from_be_bytes([
                    self.header[2],
                    self.header[3],
                    self.header[4],
                    self.header[5],
                ]);
                if id != adler32(DICTIONARY) {
                    return Err(format!("unknown zlib dictionary {id:#x}"));
                }
            }
            self.header_done = true;
        }
        let start = self.history.len();
        loop {
            let pos = self.history.len();
            if pos - start > MAX_BLOCK {
                return Err("header block too large".into());
            }
            self.history.resize(pos + 16 * 1024, 0);
            let (status, used, made) = decompress(
                &mut self.state,
                input,
                &mut self.history,
                pos,
                TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF | TINFL_FLAG_HAS_MORE_INPUT,
            );
            self.history.truncate(pos + made);
            input = &input[used..];
            match status {
                TINFLStatus::HasMoreOutput => continue,
                TINFLStatus::NeedsMoreInput if input.is_empty() => break,
                TINFLStatus::NeedsMoreInput if used == 0 && made == 0 => {
                    return Err("inflate made no progress".into());
                }
                TINFLStatus::NeedsMoreInput => continue,
                TINFLStatus::Done => break,
                other => return Err(format!("inflate: {other:?}")),
            }
        }
        let out = self.history[start..].to_vec();
        if self.history.len() > 4 * WINDOW {
            let cut = self.history.len() - WINDOW;
            self.history.drain(..cut);
        }
        Ok(out)
    }
}

/// Writes our header blocks.
pub struct Deflater(Compress);

impl Deflater {
    pub fn new() -> Self {
        Deflater(Compress::new(Compression::default(), true))
    }

    pub fn block(&mut self, plain: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(plain.len() + 64);
        let mut input = plain;
        loop {
            let before_in = self.0.total_in();
            out.reserve(256);
            self.0
                .compress_vec(input, &mut out, FlushCompress::Sync)
                .expect("deflate");
            input = &input[(self.0.total_in() - before_in) as usize..];
            // Done when all input is taken and the flush fit in the buffer.
            if input.is_empty() && out.len() < out.capacity() {
                break;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictionary_is_the_spdy3_one() {
        assert_eq!(DICTIONARY.len(), 1423);
        assert_eq!(adler32(DICTIONARY), 0xe3c6a7c2);
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Made by zlib level 9 with the dictionary and a sync flush per block,
    /// as Go's spdystream writes them.
    #[test]
    fn dictionary_blocks_from_zlib() {
        let blocks = [
            (
                "000000010000000a73747265616d74797065000000056572726f72",
                "78f9e3c6a7c202a62346703a2b294a4dcc851625aca9a08006000000ffff",
            ),
            (
                "000000010000000a73747265616d74797065000000067374646f7574",
                "c22a054ccc29f9a52500000000ffff",
            ),
            (
                "0000000300000004706f727400000004383038300000000972657175657374696400000001300000000a73747265616d747970650000000464617461",
                "02a55548b15d04ce2116061606409ab30812cd99a0e4cf6880a11b54462502000000ffff",
            ),
        ];
        let mut i = Inflater::new();
        for (plain, packed) in blocks {
            assert_eq!(i.block(&hex(packed)).unwrap(), hex(plain));
        }
    }

    #[test]
    fn our_blocks_read_back() {
        let mut d = Deflater::new();
        let mut i = Inflater::new();
        for n in 0..50 {
            let plain = format!("block {n} streamtype error port 8080 ").repeat(n + 1);
            let packed = d.block(plain.as_bytes());
            assert_eq!(i.block(&packed).unwrap(), plain.as_bytes());
        }
    }
}
