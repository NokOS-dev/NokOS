//! Builds tar streams byte by byte for the unpack tests, including ones no
//! honest tool would write.

#![allow(dead_code)]

pub const BLOCK: usize = 512;

/// One ustar header with these fields.
#[derive(Debug, Clone)]
pub struct Head<'a> {
    pub name: &'a [u8],
    pub flag: u8,
    pub mode: u32,
    pub size: u64,
    pub link: &'a [u8],
    pub uid: u32,
    pub gid: u32,
    pub mtime: u64,
    pub major: u32,
    pub minor: u32,
}

impl<'a> Head<'a> {
    pub fn new(name: &'a [u8], flag: u8) -> Self {
        Self {
            name,
            flag,
            mode: 0o644,
            size: 0,
            link: b"",
            uid: 0,
            gid: 0,
            mtime: 1_700_000_000,
            major: 0,
            minor: 0,
        }
    }

    pub fn block(&self) -> [u8; BLOCK] {
        let mut b = [0u8; BLOCK];
        assert!(self.name.len() <= 100 && self.link.len() <= 100);
        b[..self.name.len()].copy_from_slice(self.name);
        octal(&mut b[100..108], u64::from(self.mode));
        octal(&mut b[108..116], u64::from(self.uid));
        octal(&mut b[116..124], u64::from(self.gid));
        octal(&mut b[124..136], self.size);
        octal(&mut b[136..148], self.mtime);
        b[156] = self.flag;
        b[157..157 + self.link.len()].copy_from_slice(self.link);
        b[257..263].copy_from_slice(b"ustar\0");
        b[263..265].copy_from_slice(b"00");
        octal(&mut b[329..337], u64::from(self.major));
        octal(&mut b[337..345], u64::from(self.minor));
        checksum(&mut b);
        b
    }
}

fn octal(field: &mut [u8], value: u64) {
    let text = format!("{value:0width$o}\0", width = field.len() - 1);
    field.copy_from_slice(text.as_bytes());
}

/// Sets the checksum field of a header block.
pub fn checksum(b: &mut [u8; BLOCK]) {
    b[148..156].fill(b' ');
    let sum: u32 = b.iter().map(|&x| u32::from(x)).sum();
    b[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
}

/// A tar stream under construction.
#[derive(Debug, Default)]
pub struct Tar {
    pub bytes: Vec<u8>,
}

impl Tar {
    pub fn new() -> Self {
        Self::default()
    }

    /// A header block as given, then `data` padded to a block.
    pub fn raw(&mut self, block: [u8; BLOCK], data: &[u8]) -> &mut Self {
        self.bytes.extend_from_slice(&block);
        self.data(data)
    }

    pub fn data(&mut self, data: &[u8]) -> &mut Self {
        self.bytes.extend_from_slice(data);
        let pad = (BLOCK - data.len() % BLOCK) % BLOCK;
        self.bytes.extend(std::iter::repeat_n(0, pad));
        self
    }

    pub fn entry(&mut self, head: Head<'_>, data: &[u8]) -> &mut Self {
        let head = Head {
            size: data.len() as u64,
            ..head
        };
        self.raw(head.block(), data)
    }

    pub fn file(&mut self, name: &str, data: &[u8]) -> &mut Self {
        self.entry(Head::new(name.as_bytes(), b'0'), data)
    }

    pub fn dir(&mut self, name: &str) -> &mut Self {
        let head = Head {
            mode: 0o755,
            ..Head::new(name.as_bytes(), b'5')
        };
        self.entry(head, b"")
    }

    pub fn link(&mut self, flag: u8, name: &str, target: &str) -> &mut Self {
        let head = Head {
            link: target.as_bytes(),
            mode: 0o777,
            ..Head::new(name.as_bytes(), flag)
        };
        self.entry(head, b"")
    }

    pub fn symlink(&mut self, name: &str, target: &str) -> &mut Self {
        self.link(b'2', name, target)
    }

    pub fn hardlink(&mut self, name: &str, target: &str) -> &mut Self {
        self.link(b'1', name, target)
    }

    /// A pax extended header with these records for the next entry.
    pub fn pax(&mut self, records: &[(&str, &[u8])]) -> &mut Self {
        let mut data = Vec::new();
        for (key, value) in records {
            let body = [key.as_bytes(), b"=", value, b"\n"].concat();
            // The length counts its own digits.
            let mut len = body.len() + 2;
            while format!("{len} ").len() + body.len() != len {
                len += 1;
            }
            data.extend_from_slice(format!("{len} ").as_bytes());
            data.extend_from_slice(&body);
        }
        self.entry(Head::new(b"././@PaxHeader", b'x'), &data)
    }

    /// A GNU long name (`L`) or long link (`K`) for the next entry.
    pub fn gnu_long(&mut self, flag: u8, name: &[u8]) -> &mut Self {
        let data = [name, b"\0"].concat();
        self.entry(Head::new(b"././@LongLink", flag), &data)
    }

    /// Two blocks of zeros: the end.
    pub fn finish(&mut self) -> Vec<u8> {
        self.bytes.extend_from_slice(&[0; 2 * BLOCK]);
        std::mem::take(&mut self.bytes)
    }
}
