use super::*;
use crate::log::TempDir;

const T: &str = "2026-12-16T01:02:03.000000004Z";

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

fn line(stream: &str, tag: &str, content: &str) -> String {
    format!("{T} {stream} {tag} {content}\n")
}

#[test]
fn creates_directories_and_appends() {
    let dir = TempDir::new("append");
    let path = dir.0.join("ns_pod_uid/ctr/0.log");
    let mut log = LogFile::open(&path, Rotation::None).unwrap();
    log.write(Stream::Stdout, T, b"one\ntw").unwrap();
    log.write(Stream::Stderr, T, b"oops\n").unwrap();
    drop(log);
    // A restarted writer continues the same file.
    let mut log = LogFile::open(&path, Rotation::None).unwrap();
    log.write(Stream::Stdout, T, b"o\n").unwrap();
    let want = [
        line("stdout", "F", "one"),
        line("stdout", "P", "tw"),
        line("stderr", "F", "oops"),
        line("stdout", "F", "o"),
    ]
    .concat();
    assert_eq!(read(&path), want);
}

#[test]
fn rotates_before_an_entry_would_not_fit() {
    let dir = TempDir::new("rotate");
    let path = dir.0.join("0.log");
    let one = line("stdout", "F", "0123456789").len() as u64;
    let rotation = Rotation::Size {
        max_size: one * 2,
        max_files: 3,
    };
    let mut log = LogFile::open(&path, rotation).unwrap();
    for i in 0..7 {
        log.write(Stream::Stdout, T, format!("012345678{i}\n").as_bytes())
            .unwrap();
    }
    // Two entries per file, three files: entries 2 to 6 are kept.
    let file = |n| read(&rotated(&path, n));
    assert_eq!(file(0), line("stdout", "F", "0123456786"));
    assert_eq!(
        file(1),
        line("stdout", "F", "0123456784") + &line("stdout", "F", "0123456785")
    );
    assert_eq!(
        file(2),
        line("stdout", "F", "0123456782") + &line("stdout", "F", "0123456783")
    );
    assert!(!rotated(&path, 3).exists());
}

#[test]
fn one_chunk_is_cut_between_files_at_entries() {
    let dir = TempDir::new("cut");
    let path = dir.0.join("0.log");
    let one = line("stdout", "F", "a").len() as u64;
    let rotation = Rotation::Size {
        max_size: one * 2 + 1,
        max_files: 5,
    };
    let mut log = LogFile::open(&path, rotation).unwrap();
    log.write(Stream::Stdout, T, b"a\nb\nc\nd\ne\n").unwrap();
    let a = line("stdout", "F", "a");
    let b = line("stdout", "F", "b");
    assert_eq!(read(&rotated(&path, 2)), a + &b);
    assert_eq!(read(&rotated(&path, 0)), line("stdout", "F", "e"));
}

#[test]
fn an_entry_larger_than_the_limit_gets_a_file_of_its_own() {
    let dir = TempDir::new("large");
    let path = dir.0.join("0.log");
    let rotation = Rotation::Size {
        max_size: 10,
        max_files: 2,
    };
    let mut log = LogFile::open(&path, rotation).unwrap();
    log.write(Stream::Stdout, T, b"first\nsecond\n").unwrap();
    assert_eq!(read(&rotated(&path, 1)), line("stdout", "F", "first"));
    assert_eq!(read(&path), line("stdout", "F", "second"));
}

#[test]
fn gaps_left_by_an_earlier_writer_are_skipped() {
    let dir = TempDir::new("gap");
    let path = dir.0.join("0.log");
    fs::create_dir_all(&dir.0).unwrap();
    // Killed while rotating: `.2` was moved to `.3`, `.1` not yet to `.2`.
    fs::write(rotated(&path, 1), "one").unwrap();
    fs::write(rotated(&path, 3), "three").unwrap();
    let one = line("stdout", "F", "x").len() as u64;
    let rotation = Rotation::Size {
        max_size: one,
        max_files: 4,
    };
    let mut log = LogFile::open(&path, rotation).unwrap();
    log.write(Stream::Stdout, T, b"x\ny\n").unwrap();
    assert_eq!(read(&path), line("stdout", "F", "y"));
    assert_eq!(read(&rotated(&path, 1)), line("stdout", "F", "x"));
    assert_eq!(read(&rotated(&path, 2)), "one");
    assert!(!rotated(&path, 3).exists());
}

#[test]
fn a_single_file_starts_again() {
    let dir = TempDir::new("single");
    let path = dir.0.join("0.log");
    let one = line("stdout", "F", "x").len() as u64;
    let rotation = Rotation::Size {
        max_size: one,
        max_files: 1,
    };
    let mut log = LogFile::open(&path, rotation).unwrap();
    log.write(Stream::Stdout, T, b"x\ny\n").unwrap();
    assert_eq!(read(&path), line("stdout", "F", "y"));
    assert!(!rotated(&path, 1).exists());
}

#[test]
fn reopen_follows_a_rename_by_someone_else() {
    let dir = TempDir::new("reopen");
    let path = dir.0.join("0.log");
    let mut log = LogFile::open(&path, Rotation::None).unwrap();
    log.write(Stream::Stdout, T, b"old\n").unwrap();
    fs::rename(&path, dir.0.join("0.log.20261216-010203")).unwrap();
    log.reopen().unwrap();
    log.write(Stream::Stdout, T, b"new\n").unwrap();
    assert_eq!(read(&path), line("stdout", "F", "new"));
}

#[test]
fn rotated_names() {
    let path = Path::new("/var/log/pods/a/b/0.log");
    assert_eq!(rotated(path, 0), path);
    assert_eq!(rotated(path, 4), Path::new("/var/log/pods/a/b/0.log.4"));
}
