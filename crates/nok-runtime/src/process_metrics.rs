//! Process and open FD gauges for a verified cgroup v2 subtree.

/// Counts observed live thread groups and their file descriptors.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProcessMetrics {
    pub processes: u64,
    pub file_descriptors: u64,
    /// Counts socket FDs, including duplicates of the same socket.
    pub sockets: u64,
}

#[cfg(target_os = "linux")]
mod sys;
#[cfg(target_os = "linux")]
pub use sys::{read_process_metrics, read_process_metrics_until};

#[cfg(any(target_os = "linux", test))]
mod parse {
    use std::io;

    pub(super) fn tgid(line: &[u8]) -> io::Result<i32> {
        decimal(line)
            .and_then(|number| i32::try_from(number).ok())
            .filter(|pid| *pid > 0)
            .ok_or_else(|| bad("invalid TGID in cgroup.procs"))
    }

    pub(super) fn fd_name(name: &[u8]) -> bool {
        decimal(name).is_some_and(|number| i32::try_from(number).is_ok())
    }

    pub(super) fn socket_link(target: &[u8]) -> bool {
        target
            .strip_prefix(b"socket:[")
            .and_then(|rest| rest.strip_suffix(b"]"))
            .and_then(decimal)
            .is_some()
    }

    fn decimal(bytes: &[u8]) -> Option<u64> {
        if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(bytes).ok()?.parse().ok()
    }

    pub(super) fn cgroup_path(path: &[u8]) -> bool {
        path.strip_prefix(b"/").is_some_and(|relative| {
            relative.split(|b| *b == b'/').all(|part| {
                !matches!(part, b"" | b"." | b"..") && !part.iter().any(|b| matches!(b, 0 | b'\n'))
            })
        })
    }

    pub(super) fn membership(data: &[u8]) -> io::Result<&[u8]> {
        data.strip_prefix(b"0::")
            .and_then(|path| path.strip_suffix(b"\n"))
            .filter(|path| *path == b"/" || cgroup_path(path))
            .ok_or_else(|| bad("invalid or ambiguous unified proc cgroup membership"))
    }

    fn bad(message: &'static str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, message)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parses_only_numeric_tgids_and_fd_names() {
            assert_eq!(tgid(b"1").unwrap(), 1);
            assert!(fd_name(b"0"));
            for bad in [b"".as_slice(), b"+1", b"1 2", b"2147483648", b"\xff"] {
                assert!(tgid(bad).is_err());
                assert!(!fd_name(bad));
            }
            assert!(tgid(b"0").is_err());
        }

        #[test]
        fn accepts_one_unified_membership_with_exact_path_bytes() {
            assert_eq!(
                membership(b"0::/nok/ctr/groups/\xff\n").unwrap(),
                b"/nok/ctr/groups/\xff"
            );
            assert_eq!(membership(b"0::/\n").unwrap(), b"/");
            assert!(!cgroup_path(b"/"));
            for bad in [
                b"1:cpu:/nok\n".as_slice(),
                b"0::/nok\n0::/other\n",
                b"0::/nok/.\n",
                b"0::/nok//child\n",
                b"0::/nok/../child\n",
                b"0::/nok/\n",
            ] {
                assert!(membership(bad).is_err());
            }
        }

        #[test]
        fn recognizes_only_whole_kernel_socket_targets() {
            assert!(socket_link(b"socket:[18446744073709551615]"));
            for other in [
                b"pipe:[12]".as_slice(),
                b"anon_inode:[eventpoll]",
                b"/tmp/socket:[12]",
                b"socket:[12] (deleted)",
                b"socket:[12",
                b"socket:[]",
                b"socket:[18446744073709551616]",
            ] {
                assert!(!socket_link(other));
            }
        }
    }
}
