//! Presence-preserving device counters from cgroup v2 io.stat.

use std::collections::HashSet;

use super::parse::{self, MAX_INPUT, ParseError};

/// One observed device. None means the kernel did not report that key.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IoDeviceStats {
    pub major: u32,
    pub minor: u32,
    pub rbytes: Option<u64>,
    pub wbytes: Option<u64>,
    pub rios: Option<u64>,
    pub wios: Option<u64>,
}

/// Parses device rows in file order. Unused keys, including discard and
/// controller extensions, do not affect the four counters we observe.
pub fn parse_io_stat(input: &[u8]) -> Result<Vec<IoDeviceStats>, ParseError> {
    if input.len() > MAX_INPUT {
        return Err(ParseError::TooLong);
    }

    let mut devices = Vec::new();
    let mut seen = HashSet::new();
    for (index, line) in input.split(|byte| *byte == b'\n').enumerate() {
        let fail = |reason| ParseError::Line {
            line: index + 1,
            reason,
        };
        let mut fields = line
            .split(u8::is_ascii_whitespace)
            .filter(|field| !field.is_empty());
        let Some(device) = fields.next() else {
            continue;
        };

        let mut numbers = device.splitn(2, |byte| *byte == b':');
        let major = numbers
            .next()
            .and_then(device_number)
            .ok_or_else(|| fail("invalid device major"))?;
        let minor = numbers
            .next()
            .and_then(device_number)
            .ok_or_else(|| fail("invalid device minor"))?;
        if !seen.insert((major, minor)) {
            return Err(fail("duplicate device"));
        }

        let mut stats = IoDeviceStats {
            major,
            minor,
            ..IoDeviceStats::default()
        };
        for field in fields {
            let mut pair = field.splitn(2, |byte| *byte == b'=');
            let target = match pair.next() {
                Some(b"rbytes") => &mut stats.rbytes,
                Some(b"wbytes") => &mut stats.wbytes,
                Some(b"rios") => &mut stats.rios,
                Some(b"wios") => &mut stats.wios,
                _ => continue,
            };
            let value = pair
                .next()
                .and_then(counter)
                .ok_or_else(|| fail("invalid or overflowing I/O counter"))?;
            if target.replace(value).is_some() {
                return Err(fail("duplicate I/O counter"));
            }
        }
        devices.push(stats);
    }

    Ok(devices)
}

fn counter(bytes: &[u8]) -> Option<u64> {
    parse::value(bytes).ok().flatten()
}

fn device_number(bytes: &[u8]) -> Option<u32> {
    u32::try_from(counter(bytes)?).ok()
}

/// Reads io.stat relative to a verified, pinned cgroup directory.
/// The caller revalidates the workload generation after sampling.
/// None means io.stat was absent at open. An empty vector means the file
/// was observed with no device rows. Read and parse failures are errors.
#[cfg(target_os = "linux")]
pub fn read_io_metrics(
    cgroup: std::os::fd::BorrowedFd<'_>,
) -> std::io::Result<Option<Vec<IoDeviceStats>>> {
    use std::{fs::File, io};

    use rustix::fs::{Mode, OFlags, openat};
    use rustix::io::Errno;

    let fd = match openat(
        cgroup,
        c"io.stat",
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let data = super::sys::read_bounded(File::from(fd))?;
    parse_io_stat(&data)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, format!("io.stat: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_device_identity_and_observed_values() {
        let data = b"8:16 wios=353 rbytes=1459200 wbytes=314773504 rios=192 dbytes=0 dios=0\n\
                     8:0 rbytes=0 wbytes=299008000 rios=0 wios=1252 dbytes=50331648";
        assert_eq!(
            parse_io_stat(data).unwrap(),
            [
                IoDeviceStats {
                    major: 8,
                    minor: 16,
                    rbytes: Some(1_459_200),
                    wbytes: Some(314_773_504),
                    rios: Some(192),
                    wios: Some(353),
                },
                IoDeviceStats {
                    major: 8,
                    minor: 0,
                    rbytes: Some(0),
                    wbytes: Some(299_008_000),
                    rios: Some(0),
                    wios: Some(1252),
                }
            ]
        );
    }

    #[test]
    fn distinguishes_missing_counters_and_ignores_opaque_extensions() {
        assert!(parse_io_stat(b"").unwrap().is_empty());
        assert_eq!(
            parse_io_stat(
                b"8:0 future=on future=18446744073709551616 wbytes=0\n\
                  8:16 future=\xff\n\
                  8:32 rios=18446744073709551615\n"
            )
            .unwrap(),
            [
                IoDeviceStats {
                    major: 8,
                    wbytes: Some(0),
                    ..IoDeviceStats::default()
                },
                IoDeviceStats {
                    major: 8,
                    minor: 16,
                    ..IoDeviceStats::default()
                },
                IoDeviceStats {
                    major: 8,
                    minor: 32,
                    rios: Some(u64::MAX),
                    ..IoDeviceStats::default()
                }
            ]
        );
    }

    #[test]
    fn rejects_ambiguous_or_invalid_observations() {
        for (data, line) in [
            (b"8:0 rbytes=1 rbytes=1\n".as_slice(), 1),
            (b"8:0 rios=0\n08:00 wios=1\n", 2),
            (b"8:4294967296 rbytes=1\n", 1),
            (b"4294967296:0 rbytes=1\n", 1),
            (b"8:0 wios=18446744073709551616\n", 1),
            (b"8:0 wbytes=-1\n", 1),
            (b"8:0 rios\n", 1),
            (b"8:0 rios=max\n", 1),
            (b"8:0:1 rbytes=1\n", 1),
        ] {
            assert!(
                matches!(parse_io_stat(data), Err(ParseError::Line { line: at, .. }) if at == line),
                "{data:?}"
            );
        }
        assert_eq!(
            parse_io_stat(&vec![b' '; MAX_INPUT + 1]),
            Err(ParseError::TooLong)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fd_reader_distinguishes_missing_empty_zero_and_read_failure() {
        use std::fs::{self, File};
        use std::io::ErrorKind;
        use std::os::fd::AsFd;

        let root = crate::log::TempDir::new("io-metrics");
        let path = root.0.join("cgroup");
        fs::create_dir_all(&path).unwrap();
        let pinned = File::open(&path).unwrap();
        let sample = || read_io_metrics(pinned.as_fd());
        assert_eq!(sample().unwrap(), None);

        let file = path.join("io.stat");
        fs::write(&file, b"").unwrap();
        assert_eq!(sample().unwrap(), Some(vec![]));
        fs::write(&file, b"8:0 rbytes=0\n").unwrap();

        let moved = root.0.join("moved");
        fs::rename(&path, &moved).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(&file, b"8:0 rbytes=7\n").unwrap();
        assert_eq!(sample().unwrap().unwrap()[0].rbytes, Some(0));

        let pinned_file = moved.join("io.stat");
        fs::write(&pinned_file, vec![b' '; MAX_INPUT + 1]).unwrap();
        assert_eq!(sample().unwrap_err().kind(), ErrorKind::InvalidData);
        fs::remove_file(&pinned_file).unwrap();
        fs::create_dir(&pinned_file).unwrap();
        assert_eq!(sample().unwrap_err().kind(), ErrorKind::IsADirectory);
    }
}
