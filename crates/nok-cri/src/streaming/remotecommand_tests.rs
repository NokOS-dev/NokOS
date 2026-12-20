use tokio::io::duplex;

use super::super::spdy::{self, test_client::Client};
use super::*;

const ALL: Wanted = Wanted {
    stdin: true,
    stdout: true,
    stderr: true,
    tty: false,
};

#[test]
fn stream_counts() {
    assert_eq!(ALL.count(), 4);
    let tty = Wanted { tty: true, ..ALL };
    // stderr goes away, resize comes.
    assert_eq!(tty.count(), 4);
    let output = Wanted {
        stdin: false,
        stderr: false,
        ..ALL
    };
    assert_eq!(output.count(), 2);
}

#[tokio::test]
async fn streams_are_sorted_by_type() {
    let (ours, theirs) = duplex(1 << 16);
    let (_tx, mut new) = spdy::start(ours);
    let mut client = Client::new(theirs);
    for (id, kind) in [(1, "error"), (3, "stdin"), (5, "stdout"), (7, "stderr")] {
        client.open(id, &[("streamtype", kind)], false).await;
    }
    let streams = accept(&mut new, ALL, STREAMS_TIMEOUT).await.unwrap();
    assert_eq!(streams.error, 1);
    assert_eq!(streams.stdin.map(|s| s.id), Some(3));
    assert_eq!(streams.stdout, Some(5));
    assert_eq!(streams.stderr, Some(7));
    assert!(streams.resize.is_none());
}

#[tokio::test]
async fn unexpected_streams_fail() {
    let (ours, theirs) = duplex(1 << 16);
    let (_tx, mut new) = spdy::start(ours);
    let mut client = Client::new(theirs);
    client.open(1, &[("streamtype", "error")], false).await;
    // No tty was asked for.
    client.open(3, &[("streamtype", "resize")], false).await;
    let error = accept(&mut new, ALL, STREAMS_TIMEOUT).await.unwrap_err();
    assert!(error.contains("resize"), "{error}");
}

#[tokio::test]
async fn missing_streams_time_out() {
    let (ours, theirs) = duplex(1 << 16);
    let (_tx, mut new) = spdy::start(ours);
    let mut client = Client::new(theirs);
    client.open(1, &[("streamtype", "error")], false).await;
    let error = accept(&mut new, ALL, Duration::from_millis(50))
        .await
        .unwrap_err();
    assert!(error.contains("timed out"), "{error}");
}

#[test]
fn statuses_carry_the_exit_code() {
    let ok: serde_json::Value = serde_json::from_slice(&status(&Ok(0))).unwrap();
    assert_eq!(ok["status"], "Success");
    let failed: serde_json::Value = serde_json::from_slice(&status(&Ok(3))).unwrap();
    assert_eq!(failed["status"], "Failure");
    assert_eq!(failed["reason"], "NonZeroExitCode");
    assert_eq!(failed["details"]["causes"][0]["reason"], "ExitCode");
    assert_eq!(failed["details"]["causes"][0]["message"], "3");
    let broken: serde_json::Value =
        serde_json::from_slice(&status(&Err("no such container".to_owned()))).unwrap();
    assert_eq!(broken["reason"], "InternalError");
    assert_eq!(broken["message"], "no such container");
}

#[test]
fn sizes_come_whole() {
    let mut buf = br#"{"Width":100,"Height":30}{"Width":80,"#.to_vec();
    assert_eq!(
        sizes(&mut buf),
        [Size {
            width: 100,
            height: 30
        }]
    );
    assert_eq!(buf, br#"{"Width":80,"#);
    buf.extend_from_slice(br#""Height":24}"#);
    assert_eq!(
        sizes(&mut buf),
        [Size {
            width: 80,
            height: 24
        }]
    );
    assert!(buf.is_empty());
}

#[test]
fn bad_sizes_are_dropped() {
    let mut buf = br#"{"Width":-1,"Height":30}"#.to_vec();
    assert!(sizes(&mut buf).is_empty());
    assert!(buf.is_empty());
    let mut buf = b"nonsense".to_vec();
    assert!(sizes(&mut buf).is_empty());
    assert!(buf.is_empty());
    let mut buf = vec![b'['; MAX_RESIZE + 1];
    assert!(sizes(&mut buf).is_empty());
    assert!(buf.is_empty());
}
