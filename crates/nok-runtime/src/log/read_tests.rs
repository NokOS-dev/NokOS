use std::io::Write;

use super::*;
use crate::log::{LogFile, Rotation, TempDir};

fn time(i: usize) -> String {
    format!("2026-12-16T01:02:03.{i:09}Z")
}

fn contents(lines: &[Line]) -> Vec<String> {
    lines
        .iter()
        .map(|l| {
            let text = String::from_utf8_lossy(&l.content);
            match (l.stream, l.partial) {
                (Stream::Stdout, false) => text.into_owned(),
                (Stream::Stdout, true) => format!("{text}…"),
                (Stream::Stderr, false) => format!("!{text}"),
                (Stream::Stderr, true) => format!("!{text}…"),
            }
        })
        .collect()
}

/// A log of lines `0` to `count - 1`, 3 entries per file, 4 files.
fn numbered(dir: &TempDir, count: usize) -> PathBuf {
    let path = dir.0.join("0.log");
    let one = entry::len(&time(0), Stream::Stdout, b"00") as u64;
    let rotation = Rotation::Size {
        max_size: one * 3,
        max_files: 4,
    };
    let mut log = LogFile::open(&path, rotation).unwrap();
    for i in 0..count {
        log.write(Stream::Stdout, &time(i), format!("{i:02}\n").as_bytes())
            .unwrap();
    }
    path
}

#[test]
fn tail_goes_back_into_rotated_files() {
    let dir = TempDir::new("tail-rotated");
    let path = numbered(&dir, 11);
    assert_eq!(contents(&tail(&path, Some(2)).unwrap()), ["09", "10"]);
    assert_eq!(
        contents(&tail(&path, Some(5)).unwrap()),
        ["06", "07", "08", "09", "10"]
    );
    // Files hold 0-2, 3-5, 6-8 and 9-10; all four are kept.
    let all: Vec<String> = (0..11).map(|i| format!("{i:02}")).collect();
    assert_eq!(contents(&tail(&path, None).unwrap()), all);
    assert_eq!(contents(&tail(&path, Some(50)).unwrap()), all);
    assert!(tail(&path, Some(0)).unwrap().is_empty());
}

#[test]
fn tail_of_a_missing_file_is_empty() {
    let dir = TempDir::new("tail-missing");
    assert!(tail(&dir.0.join("0.log"), None).unwrap().is_empty());
}

#[test]
fn parts_are_joined_per_stream() {
    let dir = TempDir::new("join");
    let path = dir.0.join("0.log");
    let mut log = LogFile::open(&path, Rotation::None).unwrap();
    log.write(Stream::Stdout, &time(1), b"hel").unwrap();
    log.write(Stream::Stderr, &time(2), b"warn\n").unwrap();
    log.write(Stream::Stdout, &time(3), b"lo\nnext").unwrap();
    let lines = tail(&path, None).unwrap();
    assert_eq!(contents(&lines), ["!warn", "hello", "next…"]);
    // A line has the time of its first part.
    assert_eq!(lines[1].time, time(1));
    assert_eq!(contents(&tail(&path, Some(1)).unwrap()), ["next…"]);
}

#[test]
fn damaged_entries_are_skipped() {
    let dir = TempDir::new("damaged");
    let path = dir.0.join("0.log");
    fs::create_dir_all(&dir.0).unwrap();
    let text = format!(
        "garbage\n{} stdout F good\n\u{0}\u{1}\n{} stdout F also\n{} stdout F unfin",
        time(1),
        time(2),
        time(3)
    );
    fs::write(&path, text).unwrap();
    assert_eq!(contents(&tail(&path, None).unwrap()), ["good", "also"]);
}

#[test]
fn very_long_joined_lines_are_split() {
    let dir = TempDir::new("long");
    let path = dir.0.join("0.log");
    let mut log = LogFile::open(&path, Rotation::None).unwrap();
    let chunk = vec![b'x'; MAX_LINE];
    for _ in 0..(MAX_JOINED / MAX_LINE + 1) {
        log.write(Stream::Stdout, &time(0), &chunk).unwrap();
    }
    log.write(Stream::Stdout, &time(0), b"\n").unwrap();
    let lines = tail(&path, None).unwrap();
    let sizes: Vec<(usize, bool)> = lines.iter().map(|l| (l.content.len(), l.partial)).collect();
    assert_eq!(sizes, [(MAX_JOINED, true), (MAX_LINE, false)]);
}

#[test]
fn follow_continues_after_the_tail() {
    let dir = TempDir::new("follow");
    let path = dir.0.join("0.log");
    let mut log = LogFile::open(&path, Rotation::None).unwrap();
    log.write(Stream::Stdout, &time(1), b"a\nb\nhal").unwrap();
    let (lines, mut follow) = Follow::new(&path, Some(1)).unwrap();
    assert_eq!(contents(&lines), ["b"]);
    assert!(follow.poll().unwrap().is_empty());
    log.write(Stream::Stdout, &time(2), b"f\nc\n").unwrap();
    assert_eq!(contents(&follow.poll().unwrap()), ["half", "c"]);
    log.write(Stream::Stderr, &time(3), b"end").unwrap();
    assert!(follow.poll().unwrap().is_empty());
    assert_eq!(contents(&follow.unfinished()), ["!end…"]);
}

#[test]
fn follow_waits_for_a_whole_entry() {
    let dir = TempDir::new("follow-entry");
    let path = dir.0.join("0.log");
    fs::create_dir_all(&dir.0).unwrap();
    let (_, mut follow) = Follow::new(&path, None).unwrap();
    // The file appears later, and an entry is written in two goes.
    let mut file = File::create(&path).unwrap();
    let line = format!("{} stdout F slow\n", time(1));
    let (first, second) = line.split_at(10);
    file.write_all(first.as_bytes()).unwrap();
    assert!(follow.poll().unwrap().is_empty());
    file.write_all(second.as_bytes()).unwrap();
    assert_eq!(contents(&follow.poll().unwrap()), ["slow"]);
}

#[test]
fn follow_goes_through_rotation() {
    let dir = TempDir::new("follow-rotate");
    let path = dir.0.join("0.log");
    let one = entry::len(&time(0), Stream::Stdout, b"00") as u64;
    let rotation = Rotation::Size {
        max_size: one * 2,
        max_files: 3,
    };
    let mut log = LogFile::open(&path, rotation).unwrap();
    let (_, mut follow) = Follow::new(&path, None).unwrap();
    let mut seen = Vec::new();
    for i in 0..9 {
        log.write(Stream::Stdout, &time(i), format!("{i:02}\n").as_bytes())
            .unwrap();
        // Every second write: a rotation passes between polls.
        if i % 2 == 1 {
            seen.extend(contents(&follow.poll().unwrap()));
        }
    }
    seen.extend(contents(&follow.poll().unwrap()));
    let all: Vec<String> = (0..9).map(|i| format!("{i:02}")).collect();
    assert_eq!(seen, all);
}

#[test]
fn follow_starts_over_a_file_that_started_again() {
    let dir = TempDir::new("follow-truncate");
    let path = dir.0.join("0.log");
    let one = entry::len(&time(0), Stream::Stdout, b"00") as u64;
    let rotation = Rotation::Size {
        max_size: one * 2,
        max_files: 1,
    };
    let mut log = LogFile::open(&path, rotation).unwrap();
    log.write(Stream::Stdout, &time(0), b"00\n01\n").unwrap();
    let (lines, mut follow) = Follow::new(&path, None).unwrap();
    assert_eq!(contents(&lines), ["00", "01"]);
    log.write(Stream::Stdout, &time(2), b"02\n").unwrap();
    assert_eq!(contents(&follow.poll().unwrap()), ["02"]);
}
