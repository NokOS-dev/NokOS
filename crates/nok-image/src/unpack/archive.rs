//! Entries one after another from an uncompressed layer: extension headers
//! (pax, GNU long names) applied, data read through [`Data`], padding and
//! unread data skipped.

use std::io::{self, Read};

use super::tar::{
    BLOCK, Header, Kind, MAX_ENTRIES, MAX_PATH, MAX_PAX, PaxRecord, Raw, TarError, cstr,
    parse_header, parse_pax,
};

fn padding(size: u64) -> u64 {
    (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64
}

/// Reads entries one after another from an uncompressed layer.
#[derive(Debug)]
pub struct Archive<R> {
    inner: R,
    /// Data of the current entry not read yet, then its padding.
    remaining: u64,
    padding: u64,
    headers: u64,
    ended: bool,
}

impl<R: Read> Archive<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            remaining: 0,
            padding: 0,
            headers: 0,
            ended: false,
        }
    }

    /// The stream after the end of the archive, to read what follows.
    pub fn into_inner(self) -> R {
        self.inner
    }

    /// The next entry, skipping what was not read of the last one. The
    /// first block of zeros ends the archive.
    pub fn next_entry(&mut self) -> Result<Option<Header>, TarError> {
        self.skip(self.remaining + self.padding)?;
        (self.remaining, self.padding) = (0, 0);
        let mut pax = Vec::new();
        let (mut long_name, mut long_link) = (None, None);
        while !self.ended {
            let mut block = [0u8; BLOCK];
            let raw = match self.read_full(&mut block)? {
                0 => None,
                BLOCK => parse_header(&block)?,
                _ => return Err(TarError::Truncated("a header")),
            };
            let Some(raw) = raw else {
                self.ended = true;
                break;
            };
            self.headers += 1;
            if self.headers > MAX_ENTRIES {
                return Err(TarError::TooMany);
            }
            match raw.flag {
                b'x' => {
                    let data = self.extension(&raw, MAX_PAX, "a pax header")?;
                    pax.extend(parse_pax(&data)?);
                }
                b'g' => drop(self.extension(&raw, MAX_PAX, "a pax global header")?),
                b'L' => long_name = Some(self.long(&raw, "a long name")?),
                b'K' => long_link = Some(self.long(&raw, "a long link name")?),
                _ => return self.entry(raw, pax, long_name, long_link).map(Some),
            }
        }
        if !pax.is_empty() || long_name.is_some() || long_link.is_some() {
            return Err(TarError::Dangling);
        }
        Ok(None)
    }

    /// The data of the current entry.
    pub fn data(&mut self) -> Data<'_, R> {
        Data { archive: self }
    }

    fn entry(
        &mut self,
        raw: Raw,
        pax: Vec<PaxRecord>,
        long_name: Option<Vec<u8>>,
        long_link: Option<Vec<u8>>,
    ) -> Result<Header, TarError> {
        let kind = match raw.flag {
            0 if raw.name.ends_with(b"/") => Kind::Dir,
            b'0' | b'7' | 0 => Kind::File,
            b'1' => Kind::Hardlink,
            b'2' => Kind::Symlink,
            b'3' => Kind::Char,
            b'4' => Kind::Block,
            b'5' => Kind::Dir,
            b'6' => Kind::Fifo,
            b'S' => return Err(TarError::Unsupported("GNU sparse files")),
            b'M' | b'V' => return Err(TarError::Unsupported("multi-volume archives")),
            other => return Err(TarError::Type(char::from(other))),
        };
        let mut h = Header {
            path: long_name.unwrap_or(raw.name),
            link: long_link.unwrap_or(raw.link),
            kind,
            mode: (raw.mode & 0o7777) as u32,
            uid: id(raw.uid, "uid")?,
            gid: id(raw.gid, "gid")?,
            size: raw.size,
            mtime: i64::try_from(raw.mtime).map_err(|_| TarError::Number("mtime"))?,
            device: (id(raw.major, "devmajor")?, id(raw.minor, "devminor")?),
            xattrs: Vec::new(),
        };
        for (key, value) in pax {
            apply_pax(&mut h, &key, value)?;
        }
        for (what, bytes) in [("path", &h.path), ("link target", &h.link)] {
            if bytes.len() > MAX_PATH {
                return Err(TarError::TooLong {
                    what,
                    max: MAX_PATH as u64,
                });
            }
        }
        // Only files carry data, as in Go's archive/tar.
        if h.kind != Kind::File {
            h.size = 0;
        }
        (self.remaining, self.padding) = (h.size, padding(h.size));
        Ok(h)
    }

    fn extension(&mut self, raw: &Raw, max: u64, what: &'static str) -> Result<Vec<u8>, TarError> {
        if raw.size > max {
            return Err(TarError::TooLong { what, max });
        }
        let mut data = vec![0; raw.size as usize];
        if self.read_full(&mut data)? != data.len() {
            return Err(TarError::Truncated(what));
        }
        self.skip(padding(raw.size))?;
        Ok(data)
    }

    fn long(&mut self, raw: &Raw, what: &'static str) -> Result<Vec<u8>, TarError> {
        let data = self.extension(raw, MAX_PATH as u64 + 1, what)?;
        Ok(cstr(&data).to_vec())
    }

    fn skip(&mut self, n: u64) -> Result<(), TarError> {
        let skipped = io::copy(&mut (&mut self.inner).take(n), &mut io::sink())?;
        if skipped != n {
            return Err(TarError::Truncated("an entry"));
        }
        Ok(())
    }

    fn read_full(&mut self, buf: &mut [u8]) -> Result<usize, TarError> {
        let mut filled = 0;
        while filled < buf.len() {
            match self.inner.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(filled)
    }
}

fn id(value: u64, what: &'static str) -> Result<u32, TarError> {
    u32::try_from(value).map_err(|_| TarError::Number(what))
}

/// A decimal pax number; a fraction (sub-second mtime) is dropped.
fn decimal(value: &[u8], what: &'static str) -> Result<u64, TarError> {
    let int = value.split(|&b| b == b'.').next().unwrap_or_default();
    std::str::from_utf8(int)
        .ok()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse().ok())
        .ok_or(TarError::Number(what))
}

fn apply_pax(h: &mut Header, key: &[u8], value: Vec<u8>) -> Result<(), TarError> {
    match key {
        b"path" => h.path = value,
        b"linkpath" => h.link = value,
        b"size" => h.size = decimal(&value, "size")?,
        b"uid" => h.uid = id(decimal(&value, "uid")?, "uid")?,
        b"gid" => h.gid = id(decimal(&value, "gid")?, "gid")?,
        b"mtime" => {
            h.mtime =
                i64::try_from(decimal(&value, "mtime")?).map_err(|_| TarError::Number("mtime"))?;
        }
        _ if key.starts_with(b"GNU.sparse.") => {
            return Err(TarError::Unsupported("pax sparse files"));
        }
        _ => {
            if let Some(name) = key.strip_prefix(b"SCHILY.xattr.") {
                let name =
                    String::from_utf8(name.to_vec()).map_err(|_| TarError::Pax("xattr name"))?;
                h.xattrs.push((name, value));
            }
        }
    }
    Ok(())
}

/// Reads the data of one entry and no further.
#[derive(Debug)]
pub struct Data<'a, R> {
    archive: &'a mut Archive<R>,
}

impl<R: Read> Read for Data<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let a = &mut *self.archive;
        if a.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        let want = buf
            .len()
            .min(usize::try_from(a.remaining).unwrap_or(usize::MAX));
        let n = a.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the layer ends in the middle of a file",
            ));
        }
        a.remaining -= n as u64;
        Ok(n)
    }
}
