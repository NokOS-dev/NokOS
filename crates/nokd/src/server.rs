//! Management API server: TLS, limits and shutdown.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use nok_api::v1::management_service_server::ManagementServiceServer;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::server::{Connected, TcpConnectInfo};
use tonic::transport::{Server, ServerTlsConfig};

use crate::power::Power;
use crate::service::Management;

const MAX_CONNECTIONS: usize = 64;
const MAX_REQUESTS_PER_CONNECTION: u32 = 16;
/// Every request of this API is far smaller.
const MAX_REQUEST: usize = 64 * 1024;
const MAX_HEADERS: u32 = 16 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const KEEPALIVE: Duration = Duration::from_secs(30);
/// nok-init kills nokd 10 seconds after SIGTERM.
const DRAIN: Duration = Duration::from_secs(5);

/// Serves until `stopping` becomes true, then lets open requests finish.
pub async fn serve<P: Power>(
    listener: TcpListener,
    tls: ServerTlsConfig,
    service: Management<P>,
    mut stopping: watch::Receiver<bool>,
) -> Result<(), tonic::transport::Error> {
    let server = Server::builder()
        .tls_config(tls.timeout(HANDSHAKE_TIMEOUT))?
        .timeout(REQUEST_TIMEOUT)
        .concurrency_limit_per_connection(MAX_REQUESTS_PER_CONNECTION as usize)
        .load_shed(true)
        .max_concurrent_streams(MAX_REQUESTS_PER_CONNECTION)
        .http2_max_header_list_size(MAX_HEADERS)
        .http2_keepalive_interval(Some(KEEPALIVE))
        .http2_keepalive_timeout(Some(KEEPALIVE));
    let service = ManagementServiceServer::new(service).max_decoding_message_size(MAX_REQUEST);

    // `cargo xtask test vm` waits for this message.
    tracing::info!("management API listening");
    let (tx, rx) = mpsc::channel(1);
    let accepting = tokio::spawn(accept(listener, tx));
    let mut stop = stopping.clone();
    let serving =
        server.serve_with_incoming_shutdown(service, ReceiverStream::new(rx), async move {
            let _ = stop.wait_for(|stop| *stop).await;
        });
    let result = tokio::select! {
        result = serving => result,
        () = async {
            let _ = stopping.wait_for(|stop| *stop).await;
            tokio::time::sleep(DRAIN).await;
        } => {
            tracing::warn!("closing connections that did not finish");
            Ok(())
        }
    };
    accepting.abort();
    result
}

/// Accepts connections while fewer than the maximum are open; others wait in
/// the kernel.
async fn accept(listener: TcpListener, tx: mpsc::Sender<io::Result<Connection>>) {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    while let Ok(slot) = slots.clone().acquire_owned().await {
        match listener.accept().await {
            Ok((stream, _)) => {
                let _ = stream.set_nodelay(true);
                let connection = Connection {
                    stream,
                    _slot: slot,
                };
                if tx.send(Ok(connection)).await.is_err() {
                    return;
                }
            }
            Err(e) => {
                tracing::warn!("cannot accept a connection: {e}");
                // For example out of file descriptors: do not spin.
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

/// A connection that gives its slot back when closed.
#[derive(Debug)]
struct Connection {
    stream: TcpStream,
    _slot: OwnedSemaphorePermit,
}

impl Connected for Connection {
    type ConnectInfo = TcpConnectInfo;

    fn connect_info(&self) -> Self::ConnectInfo {
        self.stream.connect_info()
    }
}

impl AsyncRead for Connection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Connection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}
