//! A SPDY client for tests: what spdystream does, by hand.

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::frame::{self, Frame};
use super::zlib::{Deflater, Inflater};

/// A frame the server sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Got {
    Reply(u32),
    Data(u32, Vec<u8>, bool),
    Reset(u32, u32),
    Ping(u32),
    GoAway,
}

#[derive(Debug)]
pub struct Client<IO> {
    io: IO,
    deflater: Deflater,
    inflater: Inflater,
    buf: Vec<u8>,
}

impl<IO: AsyncRead + AsyncWrite + Unpin> Client<IO> {
    pub fn new(io: IO) -> Self {
        Self {
            io,
            deflater: Deflater::new(),
            inflater: Inflater::new(),
            buf: Vec::new(),
        }
    }

    pub async fn raw(&mut self, bytes: &[u8]) {
        self.io.write_all(bytes).await.unwrap();
    }

    /// SYN_STREAM.
    pub async fn open(&mut self, id: u32, headers: &[(&str, &str)], fin: bool) {
        let block = self.deflater.block(&frame::encode_block(headers)).unwrap();
        let len = (10 + block.len()) as u32;
        let mut b = vec![0x80, 3, 0, 1, u8::from(fin)];
        b.extend(&len.to_be_bytes()[1..]);
        b.extend(id.to_be_bytes());
        b.extend([0; 6]);
        b.extend(block);
        self.raw(&b).await;
    }

    pub async fn data(&mut self, id: u32, data: &[u8], fin: bool) {
        let mut b = Vec::new();
        frame::write_data(&mut b, id, fin, data);
        self.raw(&b).await;
    }

    pub async fn ping(&mut self, id: u32) {
        let mut b = Vec::new();
        frame::write_ping(&mut b, id);
        self.raw(&b).await;
    }

    pub async fn reset(&mut self, id: u32) {
        let mut b = Vec::new();
        frame::write_rst_stream(&mut b, id, 5);
        self.raw(&b).await;
    }

    /// Half-closes the connection.
    pub async fn close(&mut self) {
        self.io.shutdown().await.unwrap();
    }

    /// The next frame; `None` once the server closed the connection.
    pub async fn next(&mut self) -> Option<Got> {
        loop {
            if let Some((parsed, used)) = frame::parse(&self.buf).unwrap() {
                let got = match parsed {
                    Frame::SynReply { stream, block } => {
                        self.inflater.block(block).unwrap();
                        Got::Reply(stream)
                    }
                    Frame::Data { stream, fin, data } => Got::Data(stream, data.to_vec(), fin),
                    Frame::RstStream { stream, status } => Got::Reset(stream, status),
                    Frame::Ping { id } => Got::Ping(id),
                    Frame::GoAway => Got::GoAway,
                    other => panic!("the server sent {other:?}"),
                };
                self.buf.drain(..used);
                return Some(got);
            }
            let mut chunk = [0u8; 4096];
            match self.io.read(&mut chunk).await {
                Ok(0) | Err(_) => return None,
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
            }
        }
    }
}
