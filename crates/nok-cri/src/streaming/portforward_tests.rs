use std::io::{Read, Write};
use std::net::TcpListener;

use tokio::io::{DuplexStream, duplex};

use super::super::spdy::{self, test_client::Client, test_client::Got};
use super::*;

/// Connects on the host, as a host-network Pod would.
fn host() -> Connect {
    Arc::new(|port| std::net::TcpStream::connect(("127.0.0.1", port)).map_err(|e| e.to_string()))
}

fn session(allowed: Vec<u16>) -> Client<DuplexStream> {
    let (ours, theirs) = duplex(1 << 20);
    tokio::spawn(async move {
        let (tx, new) = spdy::start(ours);
        serve(tx, new, allowed, host()).await;
    });
    Client::new(theirs)
}

/// An echo server on the host that answers one connection.
fn echo() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match conn.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => conn.write_all(&buf[..n]).unwrap(),
            }
        }
    });
    port
}

/// Data and errors per stream until both streams of a pair are closed.
async fn until_closed(client: &mut Client<DuplexStream>, ids: [u32; 2]) -> [Vec<u8>; 2] {
    let mut got = [Vec::new(), Vec::new()];
    let mut open = 2;
    while open > 0 {
        match client.next().await.expect("connection closed") {
            Got::Data(id, data, fin) => {
                let slot = usize::from(id == ids[1]);
                got[slot].extend(data);
                open -= usize::from(fin);
            }
            Got::Reply(_) => {}
            other => panic!("{other:?}"),
        }
    }
    got
}

#[tokio::test]
async fn data_goes_both_ways() {
    let port = echo().to_string();
    let mut client = session(Vec::new());
    let headers = |kind| {
        [
            ("streamtype", kind),
            ("port", port.as_str()),
            ("requestid", "0"),
        ]
    };
    client.open(1, &headers("error"), false).await;
    client.open(3, &headers("data"), false).await;
    let payload: Vec<u8> = (0..200_000u32).map(|n| (n % 251) as u8).collect();
    client.data(3, &payload, false).await;
    client.data(3, b"", true).await;
    let [error, data] = until_closed(&mut client, [1, 3]).await;
    assert!(error.is_empty(), "{}", String::from_utf8_lossy(&error));
    assert_eq!(data, payload);
}

#[tokio::test]
async fn nothing_listening_is_an_error_message() {
    // Bound and closed again: nothing listens there now.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
        .to_string();
    let mut client = session(Vec::new());
    // No requestID: the pair is told by the stream IDs.
    client
        .open(5, &[("streamtype", "error"), ("port", &port)], false)
        .await;
    client
        .open(7, &[("streamtype", "data"), ("port", &port)], false)
        .await;
    let [error, data] = until_closed(&mut client, [5, 7]).await;
    let message = String::from_utf8_lossy(&error);
    assert!(
        message.contains(&format!("error forwarding port {port}")),
        "{message}"
    );
    assert!(data.is_empty());
}

#[tokio::test]
async fn ports_not_asked_for_are_refused() {
    let mut client = session(vec![80]);
    let headers = |kind| [("streamtype", kind), ("port", "81"), ("requestid", "x")];
    client.open(1, &headers("error"), false).await;
    client.open(3, &headers("data"), false).await;
    let [error, _] = until_closed(&mut client, [1, 3]).await;
    assert!(String::from_utf8_lossy(&error).contains("port 81 was not asked for"));
}

#[test]
fn ports_must_be_numbers() {
    let stream = |port: &str| Incoming {
        id: 1,
        headers: vec![("port".to_owned(), port.to_owned())],
        data: mpsc::channel(1).1,
    };
    assert_eq!(port(&stream("8080"), &[]), Ok(8080));
    assert!(port(&stream("0"), &[]).is_err());
    assert!(port(&stream("65536"), &[]).is_err());
    assert!(port(&stream("http"), &[]).is_err());
}
