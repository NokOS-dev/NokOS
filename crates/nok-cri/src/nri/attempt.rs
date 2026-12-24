//! Owns a mutation through rollback even when tonic drops its request future.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use tonic::Status;

use super::{Event, Nri};

const PENDING: u8 = 0;
const CANCELLED: u8 = 1;
const COMMITTED: u8 = 2;

struct CancelOnDrop(Arc<AtomicU8>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        let _ = self
            .0
            .compare_exchange(PENDING, CANCELLED, Ordering::AcqRel, Ordering::Acquire);
    }
}

pub(crate) struct Attempt {
    nri: Arc<Nri>,
    state: Arc<AtomicU8>,
}

impl Attempt {
    pub(crate) async fn check(&self, event: Event) -> Result<(), Status> {
        self.check_cancelled()?;
        self.nri.admit(event).await?;
        self.check_cancelled()
    }

    pub(crate) fn check_cancelled(&self) -> Result<(), Status> {
        if self.state.load(Ordering::Acquire) == CANCELLED {
            return Err(Status::cancelled(
                "CRI request cancelled before publication",
            ));
        }
        Ok(())
    }

    pub(crate) fn commit(&self) -> Result<(), Status> {
        self.state
            .compare_exchange(PENDING, COMMITTED, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| Status::cancelled("CRI request cancelled before publication"))?;
        self.nri.required()
    }
}

pub(crate) async fn run<T, F>(
    nri: Arc<Nri>,
    operation: impl FnOnce(Attempt) -> F + Send + 'static,
) -> Result<T, Status>
where
    F: Future<Output = Result<T, Status>> + Send + 'static,
    T: Send + 'static,
{
    let state = Arc::new(AtomicU8::new(PENDING));
    let _cancel = CancelOnDrop(Arc::clone(&state));
    tokio::spawn(async move {
        let _admission = nri.admission().await?;
        operation(Attempt { nri, state }).await
    })
    .await
    .map_err(|error| Status::internal(format!("NRI operation failed: {error}")))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn dropping_caller_cancels_publication_without_aborting_cleanup() {
        let ready =
            nok_config::parse(b"version: 1\nnri: {plugins: [{name: gate, index: '00'}]}").unwrap();
        let nri = Nri::new(ready.nri.unwrap());
        let (entered, wait) = oneshot::channel();
        let (release, held) = oneshot::channel();
        let (cleaned, completion) = oneshot::channel();
        let rpc = tokio::spawn(run(nri, move |attempt| async move {
            entered.send(()).unwrap();
            held.await.unwrap();
            let result = attempt.commit();
            cleaned
                .send(result.as_ref().err().map(Status::code))
                .unwrap();
            result
        }));
        wait.await.unwrap();
        rpc.abort();
        assert!(rpc.await.unwrap_err().is_cancelled());
        release.send(()).unwrap();
        assert_eq!(completion.await.unwrap(), Some(tonic::Code::Cancelled));
    }
}
