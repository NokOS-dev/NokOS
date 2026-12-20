use tokio::io::{DuplexStream, duplex};

use super::super::test_client::{Client, Got};
use super::*;

async fn session() -> (Sender, mpsc::Receiver<Incoming>, Client<DuplexStream>) {
    let (ours, theirs) = duplex(1 << 20);
    let (tx, new) = start(ours);
    (tx, new, Client::new(theirs))
}

#[tokio::test]
async fn streams_open_carry_data_and_close() {
    let (tx, mut new, mut client) = session().await;
    client.open(1, &[("streamtype", "stdin")], false).await;
    let reply = client.next().await.unwrap();
    assert_eq!(reply, Got::Reply(1));
    let mut stream = new.recv().await.unwrap();
    assert_eq!(stream.id, 1);
    assert_eq!(frame::header(&stream.headers, "streamtype"), Some("stdin"));

    client.data(1, b"abc", true).await;
    assert_eq!(&stream.data.recv().await.unwrap()[..], b"abc");
    assert!(stream.data.recv().await.is_none(), "FIN ends the data");

    assert!(tx.data(1, b"out").await);
    tx.fin(1).await;
    assert_eq!(
        client.next().await.unwrap(),
        Got::Data(1, b"out".to_vec(), false)
    );
    assert_eq!(client.next().await.unwrap(), Got::Data(1, Vec::new(), true));
    tx.go_away().await;
    assert_eq!(client.next().await.unwrap(), Got::GoAway);
    assert_eq!(client.next().await, None, "closed after GOAWAY");
}

#[tokio::test]
async fn pings_are_answered() {
    let (_tx, _new, mut client) = session().await;
    client.ping(7).await;
    assert_eq!(client.next().await.unwrap(), Got::Ping(7));
}

#[tokio::test]
async fn large_writes_are_split_into_frames() {
    let (tx, mut new, mut client) = session().await;
    client.open(1, &[("streamtype", "stdout")], true).await;
    client.next().await.unwrap();
    new.recv().await.unwrap();
    let data = vec![7u8; CHUNK * 2 + 1];
    assert!(tx.data(1, &data).await);
    let mut got = Vec::new();
    while got.len() < data.len() {
        match client.next().await.unwrap() {
            Got::Data(1, chunk, false) => {
                assert!(chunk.len() <= CHUNK);
                got.extend(chunk);
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(got, data);
}

#[tokio::test]
async fn bad_stream_ids_are_reset() {
    let (_tx, mut new, mut client) = session().await;
    client.open(2, &[], false).await;
    assert_eq!(
        client.next().await.unwrap(),
        Got::Reset(2, frame::PROTOCOL_ERROR)
    );
    client.open(5, &[], false).await;
    assert_eq!(client.next().await.unwrap(), Got::Reply(5));
    client.open(3, &[], false).await;
    assert_eq!(
        client.next().await.unwrap(),
        Got::Reset(3, frame::PROTOCOL_ERROR)
    );
    assert_eq!(new.recv().await.unwrap().id, 5);
}

#[tokio::test]
async fn a_reset_ends_the_stream_data() {
    let (_tx, mut new, mut client) = session().await;
    client.open(1, &[], false).await;
    client.next().await.unwrap();
    let mut stream = new.recv().await.unwrap();
    client.reset(1).await;
    assert!(stream.data.recv().await.is_none());
}

#[tokio::test]
async fn garbage_ends_the_session() {
    let (_tx, mut new, mut client) = session().await;
    client.raw(&[0x80, 2, 0, 1, 0, 0, 0, 0]).await;
    assert!(new.recv().await.is_none());
}

#[tokio::test]
async fn closing_the_connection_ends_open_streams() {
    let (_tx, mut new, mut client) = session().await;
    client.open(1, &[], false).await;
    client.next().await.unwrap();
    let mut stream = new.recv().await.unwrap();
    client.close().await;
    assert!(stream.data.recv().await.is_none());
    assert!(new.recv().await.is_none());
}
