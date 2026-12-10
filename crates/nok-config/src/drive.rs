//! The configuration drive: a disk with a FAT file system, found by its label,
//! holding `config.yaml` and, if given, the certificates of the management API
//! in `pki/` (see [`crate::pki`]).

/// Default label; `nok.config.label=` on the kernel command line changes it.
pub const DEFAULT_LABEL: &str = "NOKCONFIG";
pub const FILE: &str = "config.yaml";
const MAX_LABEL: usize = 11;
pub const SECTOR: usize = 512;

/// The volume label in a FAT boot sector (FAT12, FAT16 or FAT32). The sector
/// comes from a disk and is not trusted.
pub fn fat_label(sector: &[u8]) -> Option<String> {
    let sector = sector.get(..SECTOR)?;
    if sector.get(510..512)? != [0x55, 0xaa] {
        return None;
    }
    let u16_at = |i: usize| Some(u16::from_le_bytes(sector.get(i..i + 2)?.try_into().ok()?));
    let bytes_per_sector = u16_at(11)?;
    let per_cluster = *sector.get(13)?;
    if ![512, 1024, 2048, 4096].contains(&bytes_per_sector) || !per_cluster.is_power_of_two() {
        return None;
    }
    // FAT32 has no 16-bit size of the FAT, and keeps the label further on.
    let (signature, label) = if u16_at(22)? == 0 { (66, 71) } else { (38, 43) };
    if *sector.get(signature)? != 0x29 {
        return None;
    }
    let label = sector.get(label..label + MAX_LABEL)?;
    if !label.iter().all(|b| (0x20..0x7f).contains(b)) {
        return None;
    }
    let label = std::str::from_utf8(label).ok()?.trim_end();
    (!label.is_empty() && label != "NO NAME").then(|| label.to_owned())
}

/// The label to look for, from the kernel command line.
pub fn label_from_cmdline(cmdline: &str) -> Result<String, String> {
    let given = cmdline
        .split_whitespace()
        .rev()
        .find_map(|word| word.strip_prefix("nok.config.label="));
    let Some(label) = given else {
        return Ok(DEFAULT_LABEL.to_owned());
    };
    let valid = |b: u8| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-' || b == b'_';
    if label.is_empty() || label.len() > MAX_LABEL || !label.bytes().all(valid) {
        return Err(format!(
            "nok.config.label must be 1 to {MAX_LABEL} upper case letters, digits, - or _"
        ));
    }
    Ok(label.to_owned())
}

#[cfg(target_os = "linux")]
pub use linux::{Drive, DriveError, read};

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{self, File};
    use std::io::{self, Read};
    use std::path::Path;

    use rustix::mount::{MountFlags, UnmountFlags, mount, unmount};

    use super::{FILE, SECTOR, fat_label};
    use crate::pki::{self, PkiFiles, PkiFilesError};
    use crate::schema::MAX_SIZE;

    const MOUNT_POINT: &str = "/run/nok/config-drive";

    /// What a configuration drive holds.
    #[derive(Debug)]
    pub struct Drive {
        /// Name under /dev, such as `vdb`.
        pub device: String,
        pub config: Vec<u8>,
        /// The certificates in `pki/`, read on their own: a problem with them
        /// does not stop the configuration.
        pub pki: Result<Option<PkiFiles>, PkiFilesError>,
    }

    #[derive(Debug, thiserror::Error)]
    pub enum DriveError {
        #[error("more than one disk has the label {0}")]
        Ambiguous(String),
        #[error("cannot list disks: {0}")]
        List(io::Error),
        #[error("cannot mount /dev/{device}: {source}")]
        Mount { device: String, source: io::Error },
        #[error("cannot read {FILE} on /dev/{device}: {source}")]
        Read { device: String, source: io::Error },
        #[error("{FILE} on /dev/{device} is larger than {MAX_SIZE} bytes")]
        TooLarge { device: String },
    }

    /// The contents of the disk labelled `label`, or `None` if no disk has that
    /// label.
    pub fn read(label: &str) -> Result<Option<Drive>, DriveError> {
        let mut found = Vec::new();
        let entries = fs::read_dir("/sys/class/block").map_err(DriveError::List)?;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let mut sector = vec![0; SECTOR];
            let read = File::open(Path::new("/dev").join(&name))
                .and_then(|mut f| f.read_exact(&mut sector));
            if read.is_ok() && fat_label(&sector).as_deref() == Some(label) {
                found.push(name);
            }
        }
        match found.as_slice() {
            [] => Ok(None),
            [device] => {
                let (config, pki) = read_files(device)?;
                Ok(Some(Drive {
                    device: device.clone(),
                    config,
                    pki,
                }))
            }
            _ => Err(DriveError::Ambiguous(label.to_owned())),
        }
    }

    type Files = (Vec<u8>, Result<Option<PkiFiles>, PkiFilesError>);

    fn read_files(device: &str) -> Result<Files, DriveError> {
        let mount_error = |source: io::Error| DriveError::Mount {
            device: device.to_owned(),
            source,
        };
        fs::create_dir_all(MOUNT_POINT).map_err(mount_error)?;
        // Left mounted by an nokd that ended early.
        let _ = unmount(MOUNT_POINT, UnmountFlags::DETACH);
        let flags =
            MountFlags::RDONLY | MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC;
        // FAT has no owners: only root may read the files, which may hold secrets.
        mount(
            Path::new("/dev").join(device),
            MOUNT_POINT,
            "vfat",
            flags,
            c"uid=0,gid=0,umask=077",
        )
        .map_err(|e| mount_error(e.into()))?;
        let content =
            read_limited(&Path::new(MOUNT_POINT).join(FILE)).map_err(|source| {
                match source.kind() {
                    io::ErrorKind::FileTooLarge => DriveError::TooLarge {
                        device: device.to_owned(),
                    },
                    _ => DriveError::Read {
                        device: device.to_owned(),
                        source,
                    },
                }
            });
        let files =
            content.map(|config| (config, pki::read(&Path::new(MOUNT_POINT).join(pki::DIR))));
        let _ = unmount(MOUNT_POINT, UnmountFlags::DETACH);
        files
    }

    fn read_limited(path: &Path) -> io::Result<Vec<u8>> {
        let mut data = Vec::new();
        File::open(path)?
            .take(MAX_SIZE as u64 + 1)
            .read_to_end(&mut data)?;
        if data.len() > MAX_SIZE {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A FAT16 boot sector, as mkfs.fat writes it, with this label.
    fn fat16(label: &[u8; 11]) -> Vec<u8> {
        let mut sector = vec![0; SECTOR];
        sector[11..13].copy_from_slice(&512u16.to_le_bytes());
        sector[13] = 4;
        sector[22..24].copy_from_slice(&32u16.to_le_bytes());
        sector[38] = 0x29;
        sector[43..54].copy_from_slice(label);
        sector[510..512].copy_from_slice(&[0x55, 0xaa]);
        sector
    }

    fn fat32(label: &[u8; 11]) -> Vec<u8> {
        let mut sector = fat16(b"           ");
        sector[22..24].fill(0);
        sector[38] = 0;
        sector[66] = 0x29;
        sector[71..82].copy_from_slice(label);
        sector
    }

    #[test]
    fn labels_are_read_from_fat16_and_fat32() {
        assert_eq!(
            fat_label(&fat16(b"NOKCONFIG  ")).as_deref(),
            Some("NOKCONFIG")
        );
        assert_eq!(
            fat_label(&fat32(b"NOKCONFIG  ")).as_deref(),
            Some("NOKCONFIG")
        );
        assert_eq!(fat_label(&fat16(b"NO NAME    ")), None);
        assert_eq!(fat_label(&fat16(b"           ")), None);
    }

    #[test]
    fn other_sectors_have_no_label() {
        let good = fat16(b"NOKCONFIG  ");
        assert_eq!(fat_label(&good[..511]), None);
        for (position, value) in [(510, 0), (11, 7), (13, 3), (38, 0), (45, 0x1b)] {
            let mut bad = good.clone();
            bad[position] = value;
            assert_eq!(fat_label(&bad), None, "{position}");
        }
        assert_eq!(fat_label(&[0; SECTOR]), None);
    }

    #[test]
    fn label_comes_from_the_command_line() {
        assert_eq!(label_from_cmdline("quiet").unwrap(), DEFAULT_LABEL);
        let cmdline = "a nok.config.label=SEED b";
        assert_eq!(label_from_cmdline(cmdline).unwrap(), "SEED");
        for bad in [
            "nok.config.label=",
            "nok.config.label=lower",
            "nok.config.label=TOOLONGLABEL",
        ] {
            assert!(label_from_cmdline(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn random_sectors_never_panic() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let good = fat32(b"NOKCONFIG  ");
        for _ in 0..50_000 {
            let len = next() as usize % 600;
            let data: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            let _ = fat_label(&data);
            let mut changed = good.clone();
            let position = next() as usize % changed.len();
            changed[position] = next() as u8;
            let _ = fat_label(&changed);
        }
    }
}
