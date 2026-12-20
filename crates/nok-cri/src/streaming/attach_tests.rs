use std::fs;
use std::io::{Read, Write};
use std::path::Path;

use nok_runtime::log::entry;
use tokio::io::{DuplexStream, duplex};

use super::super::remotecommand::{self, Wanted};
use super::super::spdy::{self, test_client::Client, test_client::Got};
use super::*;

const TIME: &str = "2026-12-20T01:02:03.000000004Z";

fn append(path: &Path, stream: Stream, partial: bool, content: &[u8]) {
    let mut line = Vec::new();
    entry::write(&mut line, TIME, stream, partial, content);
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap()
        .write_all(&line)
        .unwrap();
}

fn temp_log(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nok-attach-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.join("0.log")
}

fn serve(target: Target, wanted: Wanted) -> (Client<DuplexStream>, JoinHandle) {
    let (ours, theirs) = duplex(1 << 20);
    let server = tokio::spawn(async move {
        let (tx, mut new) = spdy::start(ours);
        let mut streams =
            remotecommand::accept(&mut new, wanted, remotecommand::STREAMS_TIMEOUT).await?;
        let code = run(&tx, &mut new, &mut streams, target).await;
        remotecommand::finish(&tx, &streams, code.clone()).await;
        code
    });
    (Client::new(theirs), server)
}

type JoinHandle = tokio::task::JoinHandle<Result<i32, String>>;

#[tokio::test]
async fn output_after_attaching_and_input() {
    let log = temp_log("io");
    append(&log, Stream::Stdout, false, b"before attaching");
    let (mut pipe_read, pipe_write) = std::io::pipe().unwrap();
    let alive = Arc::new(AtomicBool::new(true));
    let ended = Arc::new(AtomicBool::new(false));
    let target = Target {
        log: Some(log.clone()),
        stdin: Some(OwnedFd::from(pipe_write)),
        alive: Box::new({
            let alive = Arc::clone(&alive);
            move || alive.load(Ordering::Acquire)
        }),
        input_ended: Box::new({
            let ended = Arc::clone(&ended);
            move || ended.store(true, Ordering::Release)
        }),
    };
    let wanted = Wanted {
        stdin: true,
        stdout: true,
        stderr: true,
        tty: false,
    };
    let (mut client, server) = serve(target, wanted);
    for (id, kind) in [(1, "error"), (3, "stdin"), (5, "stdout"), (7, "stderr")] {
        client.open(id, &[("streamtype", kind)], false).await;
    }
    client.data(3, b"typed", true).await;
    // Read off the runtime's thread: the server writes meanwhile.
    let typed = tokio::task::spawn_blocking(move || {
        let mut typed = [0u8; 5];
        pipe_read.read_exact(&mut typed).map(|()| typed)
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(&typed, b"typed");

    // Input flows only once the follower has its starting point, so what
    // comes right after the input is seen (as a container's answer).
    append(&log, Stream::Stdout, false, b"out");
    append(&log, Stream::Stderr, true, b"err part ");
    append(&log, Stream::Stderr, false, b"end");
    append(&log, Stream::Stdout, true, b"no newline");
    tokio::time::sleep(Duration::from_millis(300)).await;
    alive.store(false, Ordering::Release);

    let mut out = Vec::new();
    let mut err = Vec::new();
    while let Some(frame) = client.next().await {
        match frame {
            Got::Data(5, data, _) => out.extend(data),
            Got::Data(7, data, _) => err.extend(data),
            Got::GoAway => break,
            _ => {}
        }
    }
    assert_eq!(server.await.unwrap(), Ok(0));
    assert_eq!(String::from_utf8_lossy(&out), "out\nno newline");
    assert_eq!(String::from_utf8_lossy(&err), "err part end\n");
    assert!(
        ended.load(Ordering::Acquire),
        "the end of input was not reported"
    );
    let _ = fs::remove_dir_all(log.parent().unwrap());
}

#[tokio::test]
async fn a_client_that_goes_away_ends_attach() {
    let target = Target {
        log: None,
        stdin: None,
        alive: Box::new(|| true),
        input_ended: Box::new(|| {}),
    };
    let wanted = Wanted {
        stdin: false,
        stdout: true,
        stderr: false,
        tty: false,
    };
    let (mut client, server) = serve(target, wanted);
    client.open(1, &[("streamtype", "error")], false).await;
    client.open(3, &[("streamtype", "stdout")], false).await;
    client.next().await;
    client.next().await;
    client.close().await;
    let code = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("attach did not end")
        .unwrap();
    assert_eq!(code, Ok(0));
}
