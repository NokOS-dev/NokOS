//! Disks and partitions, through `/sys/class/block` and `/dev`.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::gpt::Write;

/// Sizes in `/sys` are in units of 512 bytes, whatever the sector size.
const SYS_UNIT: u64 = 512;

fn read_number(path: &Path) -> io::Result<u64> {
    fs::read_to_string(path)?
        .trim()
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, path.display().to_string()))
}

/// Whole disks that are devices: no partitions, loop or RAM disks.
pub fn disks() -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir("/sys/block")? {
        let entry = entry?;
        if entry.path().join("device").exists() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort();
    Ok(names)
}

#[derive(Debug)]
pub struct Disk {
    pub name: String,
    /// Logical sector size in bytes.
    pub sector: u64,
    pub sectors: u64,
}

impl Disk {
    pub fn open(name: &str) -> io::Result<Self> {
        let sys = Path::new("/sys/class/block").join(name);
        let sector = read_number(&sys.join("queue/logical_block_size"))?;
        if sector < SYS_UNIT || !sector.is_power_of_two() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("sector size {sector}"),
            ));
        }
        let size = read_number(&sys.join("size"))?;
        Ok(Self {
            name: name.to_owned(),
            sector,
            sectors: size.saturating_mul(SYS_UNIT) / sector,
        })
    }

    pub fn path(&self) -> String {
        format!("/dev/{}", self.name)
    }

    /// `len` bytes from sector `lba`; `None` if they cannot be read.
    pub fn read(&self, lba: u64, len: usize) -> Option<Vec<u8>> {
        read_at(&self.path(), lba.checked_mul(self.sector)?, len).ok()
    }

    /// Writes in order, each one flushed to the disk before the next.
    pub fn write(&self, writes: &[Write]) -> io::Result<()> {
        let file = OpenOptions::new().write(true).open(self.path())?;
        for w in writes {
            let at = w
                .lba
                .checked_mul(self.sector)
                .ok_or(io::ErrorKind::InvalidInput)?;
            file.write_all_at(&w.data, at)?;
            file.sync_all()?;
        }
        Ok(())
    }

    /// The partition the kernel numbered `number`, as the kernel sees it.
    pub fn partition(&self, number: u32) -> io::Result<Partition> {
        let sys = Path::new("/sys/class/block").join(&self.name);
        for entry in fs::read_dir(&sys)? {
            let dir = entry?.path();
            if read_number(&dir.join("partition")).ok() != Some(u64::from(number)) {
                continue;
            }
            let name = dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            return Ok(Partition {
                path: format!("/dev/{name}"),
                start: read_number(&dir.join("start"))?.saturating_mul(SYS_UNIT),
                bytes: read_number(&dir.join("size"))?.saturating_mul(SYS_UNIT),
            });
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("the kernel has no partition {number} on /dev/{}", self.name),
        ))
    }
}

#[derive(Debug, Clone)]
pub struct Partition {
    pub path: String,
    /// Offset on the disk, in bytes.
    pub start: u64,
    pub bytes: u64,
}

pub fn read_at(path: &str, offset: u64, len: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0; len];
    File::open(path)?.read_exact_at(&mut buf, offset)?;
    Ok(buf)
}

pub fn write_at(path: &str, offset: u64, data: &[u8]) -> io::Result<()> {
    let file = OpenOptions::new().write(true).open(path)?;
    file.write_all_at(data, offset)?;
    file.sync_all()
}
