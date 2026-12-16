use std::io::Write;
use std::os::fd::OwnedFd;
use std::path::Path;

use super::*;
use crate::log::{Line, Rotation, TempDir, tail};

fn write(fd: &OwnedFd, bytes: &[u8]) {
    let mut file = std::fs::File::from(fd.try_clone().unwrap());
    file.write_all(bytes).unwrap();
}

fn texts(lines: &[Line]) -> Vec<(Stream, String)> {
    lines
        .iter()
        .map(|l| (l.stream, String::from_utf8_lossy(&l.content).into_owned()))
        .collect()
}

#[test]
fn pipes_are_large() {
    let (stdio, pipes) = pipes().unwrap();
    assert!(stdio.stdin.is_none());
    for fd in [&pipes.stdout, &pipes.stderr] {
        assert_eq!(rustix::pipe::fcntl_getpipe_size(fd).unwrap(), PIPE_SIZE);
    }
}

#[test]
fn copies_both_streams_until_they_end() {
    let dir = TempDir::new("copy");
    let path = dir.0.join("0.log");
    let (stdio, pipes) = pipes().unwrap();
    let (out, err) = (stdio.stdout.unwrap(), stdio.stderr.unwrap());
    write(&out, b"one\ntw");
    write(&err, b"oops\n");
    write(&out, b"o\n");
    drop((out, err));
    let mut log = LogFile::open(&path, Rotation::None).unwrap();
    let copied = Output::new(pipes).copy(&mut log, |_| {}).unwrap();
    assert_eq!(
        copied,
        Copied {
            bytes: 13,
            dropped: 0
        }
    );
    let mut got = texts(&tail(&path, None).unwrap());
    // The streams are copied in no set order.
    got.sort_by_key(|(stream, text)| (stream.as_str(), text.clone()));
    assert_eq!(
        got,
        [
            (Stream::Stderr, "oops".to_owned()),
            (Stream::Stdout, "one".to_owned()),
            (Stream::Stdout, "two".to_owned()),
        ]
    );
}

#[test]
fn a_lot_of_output_arrives_whole_and_in_order() {
    let dir = TempDir::new("copy-much");
    let path = dir.0.join("0.log");
    let (stdio, pipes) = pipes().unwrap();
    let out = stdio.stdout.unwrap();
    drop(stdio.stderr);
    // More than the pipe holds: the writer waits for the copier.
    let count = 100_000;
    let writer = std::thread::spawn(move || {
        let mut file = std::fs::File::from(out);
        for i in 0..count {
            writeln!(file, "line {i:06}").unwrap();
        }
    });
    // About 5 MiB of entries: rotated, all kept.
    let rotation = Rotation::Size {
        max_size: 1024 * 1024,
        max_files: 8,
    };
    let mut log = LogFile::open(&path, rotation).unwrap();
    let copied = Output::new(pipes).copy(&mut log, |_| {}).unwrap();
    writer.join().unwrap();
    assert_eq!(copied.bytes, count as u64 * 12);
    let lines = tail(&path, None).unwrap();
    assert_eq!(lines.len(), count);
    for (i, line) in lines.iter().enumerate() {
        assert_eq!(line.content, format!("line {i:06}").as_bytes());
    }
}

#[test]
fn a_failing_log_drops_output_and_says_so_once() {
    let full = Path::new("/dev/full");
    if !full.exists() {
        return;
    }
    let (stdio, pipes) = pipes().unwrap();
    let out = stdio.stdout.unwrap();
    write(&out, b"lost\n");
    write(&out, &vec![b'x'; CHUNK * 2]);
    drop((out, stdio.stderr));
    let mut log = LogFile::open(full, Rotation::None).unwrap();
    let mut events = Vec::new();
    let copied = Output::new(pipes)
        .copy(&mut log, |e| events.push(format!("{e:?}")))
        .unwrap();
    assert_eq!(copied.bytes, 0);
    assert_eq!(copied.dropped, 5 + CHUNK as u64 * 2);
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(events[0].starts_with("Failing"), "{events:?}");
}
