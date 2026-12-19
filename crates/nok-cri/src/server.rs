//! The CRI socket: one gRPC server for the runtime and image services.

use std::convert::Infallible;
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::net::UnixListener;
use tokio::sync::watch;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::body::Body;
use tonic::codegen::{BoxFuture, Service, http};
use tonic::transport::Server;

use crate::runtime::Runtime;
use crate::v1::image_service_server::{ImageService, ImageServiceServer};
use crate::v1::runtime_service_server::RuntimeServiceServer;

/// Where kubelet finds the runtime (`containerRuntimeEndpoint`).
pub const SOCKET: &str = "/run/nok/cri.sock";

/// Path prefix of the image service's RPCs; everything else goes to the
/// runtime service, which answers unknown paths as gRPC does.
const IMAGE_SERVICE: &str = "/runtime.v1.ImageService/";
/// How long open requests may run after the stop; nok-init kills nokd 10
/// seconds after SIGTERM.
const DRAIN: Duration = Duration::from_secs(5);

/// Why the CRI server could not run.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error("{0} exists and is not a socket")]
    NotASocket(PathBuf),
    #[error("prepare {path}: {source}")]
    Prepare { path: PathBuf, source: io::Error },
    #[error("serve: {0}")]
    Serve(#[from] tonic::transport::Error),
}

/// The image service until the image RPCs (WBS 3.7): all `Unimplemented`.
#[derive(Debug, Default)]
pub struct NoImages;

impl ImageService for NoImages {}

/// Serves both CRI services on the socket at `path` until `stopping` becomes
/// true, then removes the socket.
pub async fn serve<I: ImageService>(
    path: &Path,
    runtime: Runtime,
    images: I,
    mut stopping: watch::Receiver<bool>,
) -> Result<(), ServeError> {
    let listener = listen(path)?;
    tracing::info!("CRI server listening on {}", path.display());
    let routes = Routes {
        runtime: RuntimeServiceServer::new(runtime),
        images: ImageServiceServer::new(images),
    };
    let mut stop = stopping.clone();
    let serving = Server::builder().serve_with_incoming_shutdown(
        routes,
        UnixListenerStream::new(listener),
        async move {
            let _ = stop.wait_for(|stop| *stop).await;
        },
    );
    // Kubelet keeps its connection open, and an image pull can run for
    // minutes: do not wait for them past the drain time.
    let result = tokio::select! {
        result = serving => result,
        () = async {
            let _ = stopping.wait_for(|stop| *stop).await;
            tokio::time::sleep(DRAIN).await;
        } => {
            tracing::warn!("closing CRI connections that did not finish");
            Ok(())
        }
    };
    if let Err(e) = fs::remove_file(path) {
        tracing::warn!("cannot remove {}: {e}", path.display());
    }
    result?;
    tracing::info!("CRI server stopped");
    Ok(())
}

/// Binds the socket under a temporary name, makes it owner-only and then moves
/// it into place, so that it is never reachable with looser permissions. A
/// socket left by an earlier nokd is replaced.
fn listen(path: &Path) -> Result<UnixListener, ServeError> {
    let prepare = |source| ServeError::Prepare {
        path: path.to_owned(),
        source,
    };
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_socket() => {
            return Err(ServeError::NotASocket(path.to_owned()));
        }
        Ok(_) | Err(_) => {}
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(prepare)?;
    }
    let mut name = path.as_os_str().to_owned();
    name.push(".new");
    let temporary = PathBuf::from(name);
    match fs::remove_file(&temporary) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(prepare(e)),
        _ => {}
    }
    let listener = UnixListener::bind(&temporary).map_err(prepare)?;
    let moved = fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))
        .and_then(|()| fs::rename(&temporary, path));
    if let Err(e) = moved {
        let _ = fs::remove_file(&temporary);
        return Err(prepare(e));
    }
    Ok(listener)
}

/// Sends each request to its service by path. tonic's own router would add
/// axum as a dependency.
#[derive(Debug)]
struct Routes<I: ImageService> {
    runtime: RuntimeServiceServer<Runtime>,
    images: ImageServiceServer<I>,
}

impl<I: ImageService> Clone for Routes<I> {
    fn clone(&self) -> Self {
        Self {
            runtime: self.runtime.clone(),
            images: self.images.clone(),
        }
    }
}

impl<I: ImageService> Service<http::Request<Body>> for Routes<I> {
    type Response = http::Response<Body>;
    type Error = Infallible;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        // Both generated services are always ready.
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<Body>) -> Self::Future {
        if request.uri().path().starts_with(IMAGE_SERVICE) {
            self.images.call(request)
        } else {
            self.runtime.call(request)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nok-cri-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn listen_makes_an_owner_only_socket() {
        let dir = temp_dir("mode");
        let path = dir.join("run/cri.sock");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let _listener = listen(&path).expect("listen");
            let meta = fs::symlink_metadata(&path).expect("socket");
            assert!(meta.file_type().is_socket());
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
            assert!(!dir.join("run/cri.sock.new").exists());
        });
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn listen_replaces_an_old_socket() {
        let dir = temp_dir("old");
        let path = dir.join("cri.sock");
        drop(std::os::unix::net::UnixListener::bind(&path).expect("old socket"));
        listen(&path).expect("listen over the old socket");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn listen_keeps_other_files() {
        let dir = temp_dir("file");
        let path = dir.join("cri.sock");
        fs::write(&path, b"not a socket").expect("file");
        let error = listen(&path).expect_err("must not replace a file");
        assert!(matches!(error, ServeError::NotASocket(_)));
        assert_eq!(fs::read(&path).expect("kept"), b"not a socket");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn serve_stops_and_removes_the_socket() {
        let dir = temp_dir("stop");
        let path = dir.join("cri.sock");
        let (stop, stopping) = watch::channel(false);
        let server = tokio::spawn({
            let path = path.clone();
            async move {
                let runtime = crate::runtime::tests::test_runtime();
                serve(&path, runtime, NoImages, stopping).await
            }
        });
        for _ in 0..100 {
            if path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(path.exists(), "socket did not appear");
        tokio::net::UnixStream::connect(&path)
            .await
            .expect("connect");
        stop.send(true).expect("stop");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("stopped in time")
            .expect("task")
            .expect("served");
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
