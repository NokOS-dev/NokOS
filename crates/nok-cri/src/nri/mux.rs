//! Bounded framing for the two logical streams of an NRI connection.

use std::io::{self, ErrorKind};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::Mutex;
use tokio::task::JoinSet;

const PLUGIN: u32 = 1;
const RUNTIME: u32 = 2;
const MAX_FRAME: usize = (4 << 20) + 10;
const CHANNEL_BUFFER: usize = 64 * 1024;
const FRAME_TIMEOUT: Duration = Duration::from_secs(5);

pub fn start(trunk: UnixStream) -> (DuplexStream, DuplexStream, JoinSet<io::Result<()>>) {
    let (read, write) = trunk.into_split();
    let output = Arc::new(Mutex::new(write));
    let (plugin, plugin_wire) = tokio::io::duplex(CHANNEL_BUFFER);
    let (runtime, runtime_wire) = tokio::io::duplex(CHANNEL_BUFFER);
    let (plug_read, plug_write) = tokio::io::split(plugin_wire);
    let (run_read, run_write) = tokio::io::split(runtime_wire);

    let mut tasks = JoinSet::new();
    tasks.spawn(receive(read, plug_write, run_write));
    tasks.spawn(send(plug_read, PLUGIN, Arc::clone(&output)));
    tasks.spawn(send(run_read, RUNTIME, output));
    (plugin, runtime, tasks)
}

async fn receive(
    mut input: impl AsyncRead + Unpin,
    mut plugin: impl AsyncWrite + Unpin + Send,
    mut runtime: impl AsyncWrite + Unpin + Send,
) -> io::Result<()> {
    let mut data = vec![0; CHANNEL_BUFFER];
    loop {
        // Idle plugins are fine. Once a frame starts, its header, payload and
        // forwarding to ttrpc must all finish within the frame budget.
        let first = input.read_u8().await?;
        tokio::time::timeout(FRAME_TIMEOUT, async {
            let mut header = [0; 4];
            header[0] = first;
            input.read_exact(&mut header[1..]).await?;
            let id = u32::from_be_bytes(header);
            let mut length = input.read_u32().await? as usize;
            let channel: &mut (dyn AsyncWrite + Unpin + Send) = match id {
                PLUGIN => &mut plugin,
                RUNTIME => &mut runtime,
                _ => {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "unknown NRI mux channel",
                    ));
                }
            };
            if length == 0 || length > MAX_FRAME {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "invalid NRI mux frame length",
                ));
            }
            while length != 0 {
                let count = length.min(data.len());
                input.read_exact(&mut data[..count]).await?;
                channel.write_all(&data[..count]).await?;
                length -= count;
            }
            Ok(())
        })
        .await
        .map_err(|_| io::Error::new(ErrorKind::TimedOut, "NRI mux frame expired"))??;
    }
}

async fn send(
    mut channel: impl AsyncRead + Unpin,
    id: u32,
    output: Arc<Mutex<OwnedWriteHalf>>,
) -> io::Result<()> {
    let mut data = vec![0; CHANNEL_BUFFER];
    loop {
        let count = channel.read(&mut data).await?;
        if count == 0 {
            return Ok(());
        }
        let mut write = output.lock().await;
        write.write_u32(id).await?;
        write.write_u32(count as u32).await?;
        write.write_all(&data[..count]).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_validation_is_bounded() {
        for (id, length, bytes, expected) in [
            (3, 1, Vec::new(), ErrorKind::InvalidData),
            (1, MAX_FRAME as u32 + 1, Vec::new(), ErrorKind::InvalidData),
            (2, 2, vec![5], ErrorKind::UnexpectedEof),
        ] {
            let (mut remote, local) = UnixStream::pair().unwrap();
            let (_plugin, _runtime, mut tasks) = start(local);
            remote.write_u32(id).await.unwrap();
            remote.write_u32(length).await.unwrap();
            remote.write_all(&bytes).await.unwrap();
            remote.shutdown().await.unwrap();
            let result = tasks.join_next().await.unwrap().unwrap();
            assert_eq!(result.unwrap_err().kind(), expected);
        }
    }
}
