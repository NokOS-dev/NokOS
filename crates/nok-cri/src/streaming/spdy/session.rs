//! The server side of a SPDY/3.1 session on an upgraded connection. No flow
//! control (spdystream has none), no server push, no priorities: streams
//! are opened by the peer, and a reader and a writer task move the frames.

use std::collections::HashMap;

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

use super::frame::{self, Frame, Headers};
use super::zlib::{Deflater, Inflater};

/// Most bytes put in one DATA frame.
const CHUNK: usize = 32 * 1024;
/// Streams open at once in one session: exec needs five, port forwarding two
/// per connection.
pub const MAX_STREAMS: usize = 128;
/// Frames queued for the writer, and chunks for one stream's reader.
const QUEUE: usize = 64;

/// A stream the peer opened. `data` ends when the peer half-closes or
/// resets it, or the session ends.
#[derive(Debug)]
pub struct Incoming {
    pub id: u32,
    pub headers: Headers,
    pub data: mpsc::Receiver<Bytes>,
}

impl Incoming {
    /// Takes the data out, leaving an ended receiver.
    pub fn take_data(&mut self) -> mpsc::Receiver<Bytes> {
        std::mem::replace(&mut self.data, mpsc::channel(1).1)
    }
}

#[derive(Debug)]
enum Out {
    Reply(u32),
    Data(u32, Bytes, bool),
    Reset(u32, u32),
    Ping(u32),
    GoAway,
}

/// Writes frames to the session; cheap to clone. The session's writer ends
/// once every clone is gone or [`Sender::go_away`] is sent.
#[derive(Clone, Debug)]
pub struct Sender(mpsc::Sender<Out>);

impl Sender {
    /// Sends `data` on stream `id`; false once the session is gone.
    pub async fn data(&self, id: u32, data: &[u8]) -> bool {
        for piece in data.chunks(CHUNK) {
            let out = Out::Data(id, Bytes::copy_from_slice(piece), false);
            if self.0.send(out).await.is_err() {
                return false;
            }
        }
        true
    }

    /// Our half of stream `id` is done.
    pub async fn fin(&self, id: u32) {
        let _ = self.0.send(Out::Data(id, Bytes::new(), true)).await;
    }

    /// Ends the session: the writer sends GOAWAY and closes the connection.
    pub async fn go_away(&self) {
        let _ = self.0.send(Out::GoAway).await;
    }
}

/// Starts a session on `io`: returns the sender and the streams the peer
/// opens, which end with the connection.
pub fn start<IO>(io: IO) -> (Sender, mpsc::Receiver<Incoming>)
where
    IO: AsyncRead + AsyncWrite + Send + 'static,
{
    let (rd, wr) = tokio::io::split(io);
    let (out_tx, out_rx) = mpsc::channel(QUEUE);
    let (new_tx, new_rx) = mpsc::channel(16);
    tokio::spawn(writer(wr, out_rx));
    let replies = out_tx.clone();
    tokio::spawn(async move {
        if let Err(e) = reader(rd, &replies, &new_tx).await {
            tracing::debug!("streaming: session ended: {e}");
        }
    });
    (Sender(out_tx), new_rx)
}

async fn writer<W: AsyncWrite + Unpin>(mut wr: W, mut rx: mpsc::Receiver<Out>) {
    let mut deflater = Deflater::new();
    let mut last_stream = 0;
    while let Some(out) = rx.recv().await {
        let mut buf = Vec::new();
        let last = matches!(out, Out::GoAway);
        match out {
            Out::Reply(id) => {
                last_stream = last_stream.max(id);
                match deflater.block(&frame::encode_block(&[])) {
                    Ok(block) => frame::write_syn_reply(&mut buf, id, &block),
                    Err(e) => {
                        tracing::warn!("streaming: {e}");
                        break;
                    }
                }
            }
            Out::Data(id, data, fin) => frame::write_data(&mut buf, id, fin, &data),
            Out::Reset(id, status) => frame::write_rst_stream(&mut buf, id, status),
            Out::Ping(id) => frame::write_ping(&mut buf, id),
            Out::GoAway => frame::write_go_away(&mut buf, last_stream),
        }
        if wr.write_all(&buf).await.is_err() || last {
            break;
        }
    }
    let _ = wr.shutdown().await;
}

async fn reader<R: AsyncRead + Unpin>(
    mut rd: R,
    out: &mpsc::Sender<Out>,
    new_tx: &mpsc::Sender<Incoming>,
) -> Result<(), String> {
    let mut inflater = Inflater::new();
    let mut streams: HashMap<u32, mpsc::Sender<Bytes>> = HashMap::new();
    let mut last_opened = 0;
    let mut buf = Vec::new();
    loop {
        let mut head = [0u8; frame::HEADER_LEN];
        if rd.read_exact(&mut head).await.is_err() {
            return Ok(());
        }
        let len = frame::payload_len(&head).map_err(|e| e.to_string())?;
        buf.clear();
        buf.extend_from_slice(&head);
        buf.resize(frame::HEADER_LEN + len, 0);
        rd.read_exact(&mut buf[frame::HEADER_LEN..])
            .await
            .map_err(|e| format!("read: {e}"))?;
        let Some((parsed, _)) = frame::parse(&buf).map_err(|e| e.to_string())? else {
            return Err("frame shorter than its length".to_owned());
        };
        match parsed {
            Frame::Data { stream, fin, data } => {
                if let Some(tx) = streams.get(&stream)
                    && !data.is_empty()
                {
                    // A reader that is gone no longer wants the data.
                    let _ = tx.send(Bytes::copy_from_slice(data)).await;
                }
                if fin {
                    streams.remove(&stream);
                }
            }
            Frame::SynStream { stream, fin, block } => {
                // Inflated even for a refused stream, to keep the zlib
                // stream in step.
                let plain = inflater.block(block).map_err(|e| e.to_string())?;
                let headers = frame::parse_block(&plain).map_err(|e| e.to_string())?;
                // Client streams have odd IDs that only grow.
                let status = if stream % 2 == 0 || stream <= last_opened {
                    Some(frame::PROTOCOL_ERROR)
                } else if streams.len() >= MAX_STREAMS {
                    Some(frame::REFUSED_STREAM)
                } else {
                    None
                };
                last_opened = last_opened.max(stream);
                if let Some(status) = status {
                    out.send(Out::Reset(stream, status))
                        .await
                        .map_err(|_| "session closed")?;
                    continue;
                }
                let (tx, rx) = mpsc::channel(QUEUE);
                if !fin {
                    streams.insert(stream, tx);
                }
                out.send(Out::Reply(stream))
                    .await
                    .map_err(|_| "session closed")?;
                let incoming = Incoming {
                    id: stream,
                    headers,
                    data: rx,
                };
                if new_tx.send(incoming).await.is_err() {
                    return Ok(());
                }
            }
            Frame::SynReply { block, .. } | Frame::Headers { block, .. } => {
                inflater.block(block).map_err(|e| e.to_string())?;
            }
            Frame::RstStream { stream, .. } => {
                streams.remove(&stream);
            }
            Frame::Ping { id } => {
                out.send(Out::Ping(id))
                    .await
                    .map_err(|_| "session closed")?;
            }
            Frame::GoAway => return Ok(()),
            Frame::Ignored => {}
        }
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
