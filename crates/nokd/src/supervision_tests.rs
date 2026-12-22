use super::*;
use nok_runtime::log::Stream;
use std::fs;
use std::io::Write;
use std::time::{Duration, Instant};

fn wait_for(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < deadline, "copy did not finish in time");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn contains(path: &Path, line: &str) -> bool {
    fs::read_to_string(path).is_ok_and(|text| text.contains(line))
}

#[test]
fn idle_reopen_serializes_requests_and_keeps_the_old_writer_on_failure() {
    let dir = std::env::temp_dir().join(format!("nokd-reopen-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let path = dir.join("0.log");
    let old = dir.join("0.log.rotated");
    let (reader, mut out) = std::io::pipe().unwrap();
    let (err_reader, mut err) = std::io::pipe().unwrap();
    let output = Output::from_sources(vec![
        (Stream::Stdout, reader.into()),
        (Stream::Stderr, err_reader.into()),
    ]);
    let log = start_copy("test", &path, output, true).unwrap().unwrap();
    writeln!(out, "before").unwrap();
    wait_for(|| contains(&path, "stdout F before\n"));
    fs::rename(&path, &old).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(log.reopen().is_err());
    writeln!(err, "after-failure").unwrap();
    wait_for(|| contains(&old, "stderr F after-failure\n"));
    fs::remove_dir(&path).unwrap();
    let frozen = fs::read(&old).unwrap();

    // No new pipe data is needed to complete either request.
    std::thread::scope(|scope| {
        let first = scope.spawn(|| log.reopen());
        let second = scope.spawn(|| log.reopen());
        first.join().unwrap().unwrap();
        second.join().unwrap().unwrap();
    });
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    writeln!(out, "after").unwrap();
    writeln!(err, "new-error").unwrap();
    drop((out, err));
    wait_for(|| log.0.strong_count() == 0);
    assert_eq!(fs::read(&old).unwrap(), frozen);
    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(text.lines().count(), 2);
    assert!(text.contains("stdout F after\n"));
    assert!(text.contains("stderr F new-error\n"));
    fs::remove_file(&path).unwrap();
    assert_eq!(log.reopen().unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    assert!(!path.exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn only_debug_copies_rotate_by_size() {
    let dir = std::env::temp_dir().join(format!("nokd-log-rotation-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    for cri in [true, false] {
        let path = dir.join(if cri { "cri.log" } else { "debug.log" });
        let old = nok_runtime::log::rotated(&path, 1);
        fs::File::create(&path)
            .unwrap()
            .set_len(10 * 1024 * 1024)
            .unwrap();
        let (reader, mut writer) = std::io::pipe().unwrap();
        let output = Output::from_sources(vec![(Stream::Stdout, reader.into())]);
        let log = start_copy("test", &path, output, cri).unwrap().unwrap();
        writeln!(writer, "next").unwrap();
        drop(writer);
        wait_for(|| log.0.strong_count() == 0);
        assert_eq!(old.exists(), !cri);
        assert!(contains(&path, "stdout F next\n"));
    }
    fs::remove_dir_all(dir).unwrap();
}
