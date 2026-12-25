use std::collections::HashMap;
use std::process::Command;

use tokio::io::{DuplexStream, duplex};
use tokio::sync::oneshot;

use super::super::remotecommand::{self, Wanted};
use super::super::spdy::{self, test_client::Client, test_client::Got};
use super::*;

fn sh(script: &str) -> Command {
    let mut command = Command::new("sh");
    command.args(["-c", script]);
    command
}

/// Serves one exec session of `command` on a duplex and returns the client.
fn serve(
    command: Command,
    wanted: Wanted,
) -> (Client<DuplexStream>, JoinHandle<Result<i32, String>>) {
    let (ours, theirs) = duplex(1 << 20);
    let server = tokio::spawn(async move {
        let (tx, mut new) = spdy::start(ours);
        let mut streams =
            remotecommand::accept(&mut new, wanted, remotecommand::STREAMS_TIMEOUT).await?;
        let code = run(&tx, &mut new, &mut streams, command, wanted.tty).await;
        remotecommand::finish(&tx, &streams, code.clone()).await;
        code
    });
    (Client::new(theirs), server)
}

/// Everything the server sent on each stream, until it went away.
async fn collect(client: &mut Client<DuplexStream>) -> HashMap<u32, Vec<u8>> {
    let mut got: HashMap<u32, Vec<u8>> = HashMap::new();
    while let Some(frame) = client.next().await {
        match frame {
            Got::Data(id, data, _) => got.entry(id).or_default().extend(data),
            Got::GoAway => break,
            _ => {}
        }
    }
    got
}

const PIPES: Wanted = Wanted {
    stdin: true,
    stdout: true,
    stderr: true,
    tty: false,
};

#[tokio::test]
async fn pipes_carry_input_output_and_the_exit_code() {
    let (mut client, server) = serve(sh("cat; echo err >&2; exit 3"), PIPES);
    for (id, kind) in [(1, "error"), (3, "stdin"), (5, "stdout"), (7, "stderr")] {
        client.open(id, &[("streamtype", kind)], false).await;
    }
    client.data(3, b"hello", true).await;
    let got = collect(&mut client).await;
    assert_eq!(server.await.unwrap(), Ok(3));
    assert_eq!(got[&5], b"hello");
    assert_eq!(got[&7], b"err\n");
    let status: serde_json::Value = serde_json::from_slice(&got[&1]).unwrap();
    assert_eq!(status["details"]["causes"][0]["message"], "3");
}

#[tokio::test]
async fn disconnect_cancels_command_preparation() {
    let (streams, mut new) = mpsc::channel(1);
    let (entered, started) = oneshot::channel();
    let (release, pending) = oneshot::channel();
    let session = tokio::spawn(async move {
        prepare(&mut new, async {
            entered.send(()).unwrap();
            pending.await.unwrap();
            Ok(sh("exit 0"))
        })
        .await
    });
    started.await.unwrap();
    drop(streams);
    let prepared = tokio::time::timeout(Duration::from_secs(1), session)
        .await
        .unwrap()
        .unwrap();
    assert!(prepared.is_none());
    assert!(release.send(()).is_err());
}

#[test]
fn closed_session_prevents_spawn() {
    let (streams, new) = mpsc::channel(1);
    drop(streams);
    let mut command = tokio::process::Command::new("/nonexistent/nok-cri-exec");
    assert_eq!(
        spawn(&mut command, &new).unwrap_err(),
        "the connection closed"
    );
}

#[tokio::test]
async fn a_client_that_goes_away_ends_the_command() {
    let wanted = Wanted {
        stdin: false,
        stderr: false,
        ..PIPES
    };
    let (mut client, server) = serve(sh("echo ready; exec sleep 30"), wanted);
    client.open(1, &[("streamtype", "error")], false).await;
    client.open(3, &[("streamtype", "stdout")], false).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(frame) = client.next().await {
            if matches!(frame, Got::Data(3, data, _) if data == b"ready\n") {
                return;
            }
        }
        panic!("the command did not start");
    })
    .await
    .unwrap();
    client.close().await;
    let code = tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("the command was not ended")
        .unwrap();
    assert_eq!(code, Ok(128 + 9));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_tty_takes_its_size() {
    let wanted = Wanted {
        stderr: false,
        tty: true,
        ..PIPES
    };
    let (mut client, server) = serve(sh("read x; stty size; exit 5"), wanted);
    for (id, kind) in [(1, "error"), (3, "stdin"), (5, "stdout"), (7, "resize")] {
        client.open(id, &[("streamtype", kind)], false).await;
    }
    client.data(7, br#"{"Width":100,"Height":30}"#, false).await;
    // Give the size time to land before the command reads it.
    tokio::time::sleep(Duration::from_millis(100)).await;
    client.data(3, b"go\n", false).await;
    let got = collect(&mut client).await;
    assert_eq!(server.await.unwrap(), Ok(5));
    let text = String::from_utf8_lossy(&got[&5]);
    assert!(text.contains("30 100"), "{text:?}");
}

#[tokio::test]
async fn sync_output_and_exit_code() {
    let out = run_sync(sh("echo out; echo err >&2; exit 4"), None)
        .await
        .unwrap();
    assert_eq!(
        out,
        SyncOutput {
            stdout: b"out\n".to_vec(),
            stderr: b"err\n".to_vec(),
            code: 4
        }
    );
}

#[tokio::test]
async fn sync_times_out() {
    let started = std::time::Instant::now();
    let result = run_sync(sh("exec sleep 30"), Some(Duration::from_millis(100))).await;
    assert!(matches!(result, Err(SyncError::Timeout(_))), "{result:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn sync_output_is_capped() {
    let script = format!("head -c {} /dev/zero", MAX_SYNC_OUTPUT + 12345);
    let out = run_sync(sh(&script), None).await.unwrap();
    assert_eq!(out.code, 0);
    assert_eq!(out.stdout.len(), MAX_SYNC_OUTPUT);
}
