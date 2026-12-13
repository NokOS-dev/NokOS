//! Tar headers of image layers: ustar, pax extended headers and GNU long
//! names (#73 decision 1). Only parses; [`super::archive`] reads entries in
//! order. Never panics on any input; [`parse_header`] and [`parse_pax`] are
//! fuzzing entry points (WBS 2.7).

use std::io;

pub const BLOCK: usize = 512;
/// Largest pax extended header.
pub const MAX_PAX: u64 = 1 << 20;
/// Longest path or link target.
pub const MAX_PATH: usize = 4096;
/// Most headers in one layer, extension headers included.
pub const MAX_ENTRIES: u64 = 1_000_000;

#[derive(Debug, thiserror::Error)]
pub enum TarError {
    #[error("read: {0}")]
    Io(#[from] io::Error),
    #[error("the layer ends in the middle of {0}")]
    Truncated(&'static str),
    #[error("header checksum does not match")]
    Checksum,
    #[error("bad number in the {0} field")]
    Number(&'static str),
    #[error("bad pax extended header: {0}")]
    Pax(&'static str),
    #[error("unsupported entry type {0:?}")]
    Type(char),
    #[error("unsupported: {0}")]
    Unsupported(&'static str),
    #[error("{what} is longer than {max} bytes")]
    TooLong { what: &'static str, max: u64 },
    #[error("more than {MAX_ENTRIES} entries")]
    TooMany,
    #[error("an extension header is not followed by an entry")]
    Dangling,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Hardlink,
    Fifo,
    Char,
    Block,
}

/// An entry with its extensions applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub path: Vec<u8>,
    /// Target of a link; empty otherwise.
    pub link: Vec<u8>,
    pub kind: Kind,
    /// Permission bits with setuid, setgid and sticky.
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    /// Bytes of data; 0 for everything but files.
    pub size: u64,
    pub mtime: i64,
    /// Major and minor numbers of a device.
    pub device: (u32, u32),
    /// From pax `SCHILY.xattr.*` records.
    pub xattrs: Vec<(String, Vec<u8>)>,
}

/// One 512-byte header as written, before extensions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Raw {
    pub name: Vec<u8>,
    pub link: Vec<u8>,
    pub flag: u8,
    pub mode: u64,
    pub uid: u64,
    pub gid: u64,
    pub size: u64,
    pub mtime: u64,
    pub major: u64,
    pub minor: u64,
}

/// A pax record: key and value.
pub type PaxRecord = (Vec<u8>, Vec<u8>);

/// Parses one header block; `None` for a block of zeros (the end).
pub fn parse_header(block: &[u8; BLOCK]) -> Result<Option<Raw>, TarError> {
    if block.iter().all(|&b| b == 0) {
        return Ok(None);
    }
    let stored = number(&block[148..156], "checksum")?;
    let (mut unsigned, mut signed) = (0u64, 0i64);
    for (i, &b) in block.iter().enumerate() {
        let b = if (148..156).contains(&i) { b' ' } else { b };
        unsigned += u64::from(b);
        signed += i64::from(b as i8);
    }
    if stored != unsigned && i64::try_from(stored).ok() != Some(signed) {
        return Err(TarError::Checksum);
    }
    let mut name = cstr(&block[0..100]).to_vec();
    // POSIX ustar has a name prefix; GNU ("ustar  \0") uses that space for
    // other fields.
    if &block[257..263] == b"ustar\0" {
        let prefix = cstr(&block[345..500]);
        if !prefix.is_empty() {
            name = [prefix, b"/", &name].concat();
        }
    }
    Ok(Some(Raw {
        name,
        link: cstr(&block[157..257]).to_vec(),
        flag: block[156],
        mode: number(&block[100..108], "mode")?,
        uid: number(&block[108..116], "uid")?,
        gid: number(&block[116..124], "gid")?,
        size: number(&block[124..136], "size")?,
        mtime: number(&block[136..148], "mtime")?,
        major: number(&block[329..337], "devmajor")?,
        minor: number(&block[337..345], "devminor")?,
    }))
}

/// The bytes before the first NUL.
pub fn cstr(field: &[u8]) -> &[u8] {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    &field[..end]
}

/// Octal, or GNU base-256 when the high bit is set (negative refused).
fn number(field: &[u8], what: &'static str) -> Result<u64, TarError> {
    let bad = || TarError::Number(what);
    if let Some((&first, rest)) = field.split_first()
        && first & 0x80 != 0
    {
        if first == 0xff {
            return Err(bad());
        }
        let mut value = u64::from(first & 0x7f);
        for &b in rest {
            value = value.checked_mul(256).ok_or_else(bad)? | u64::from(b);
        }
        return Ok(value);
    }
    let text = field
        .iter()
        .copied()
        .skip_while(|&b| b == b' ')
        .take_while(|&b| b != 0 && b != b' ');
    let mut value = 0u64;
    for b in text {
        if !(b'0'..=b'7').contains(&b) {
            return Err(bad());
        }
        value = value
            .checked_mul(8)
            .and_then(|v| v.checked_add(u64::from(b - b'0')))
            .ok_or_else(bad)?;
    }
    Ok(value)
}

/// Parses pax records, `"<length> <key>=<value>\n"`; trailing zeros end them.
pub fn parse_pax(data: &[u8]) -> Result<Vec<PaxRecord>, TarError> {
    let mut records = Vec::new();
    let mut rest = data;
    while !rest.iter().all(|&b| b == 0) {
        let space = rest
            .iter()
            .position(|&b| b == b' ')
            .ok_or(TarError::Pax("no length"))?;
        let digits = &rest[..space];
        if digits.is_empty() || digits.len() > 9 || !digits.iter().all(u8::is_ascii_digit) {
            return Err(TarError::Pax("bad length"));
        }
        let len = digits
            .iter()
            .fold(0usize, |n, &d| n * 10 + usize::from(d - b'0'));
        if len <= space + 1 || len > rest.len() {
            return Err(TarError::Pax("bad length"));
        }
        let record = rest[space + 1..len]
            .strip_suffix(b"\n")
            .ok_or(TarError::Pax("no newline"))?;
        let eq = record
            .iter()
            .position(|&b| b == b'=')
            .ok_or(TarError::Pax("no '='"))?;
        records.push((record[..eq].to_vec(), record[eq + 1..].to_vec()));
        rest = &rest[len..];
    }
    Ok(records)
}
