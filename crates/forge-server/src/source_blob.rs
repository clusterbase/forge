use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};

use forge_protocol::v1::GetBlobResponse;
use tokio::sync::mpsc;
use tonic::{Status, codegen::tokio_stream::Stream};

use crate::source_service::SourceAdmission;

const BLOB_CHUNK_BYTES: usize = 64 * 1_024;

pub(super) type BlobStream =
    Pin<Box<dyn Stream<Item = Result<GetBlobResponse, Status>> + Send + 'static>>;

pub(super) struct BlobBody {
    bytes: Arc<[u8]>,
    admission: Arc<SourceAdmission>,
}

struct BlobStreamState {
    receiver: mpsc::Receiver<GetBlobResponse>,
    deadline_exceeded: Arc<AtomicBool>,
    terminal_emitted: bool,
}

impl BlobBody {
    pub(super) const fn new(bytes: Arc<[u8]>, admission: Arc<SourceAdmission>) -> Self {
        Self { bytes, admission }
    }
}

impl Stream for BlobStreamState {
    type Item = Result<GetBlobResponse, Status>;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let state = self.get_mut();
        match Pin::new(&mut state.receiver).poll_recv(context) {
            Poll::Ready(Some(response)) => Poll::Ready(Some(Ok(response))),
            Poll::Ready(None)
                if !state.terminal_emitted && state.deadline_exceeded.load(Ordering::Acquire) =>
            {
                state.terminal_emitted = true;
                Poll::Ready(Some(Err(Status::deadline_exceeded(
                    "source query timed out",
                ))))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

pub(super) fn blob_stream(body: BlobBody, deadline: tokio::time::Instant) -> BlobStream {
    let (sender, receiver) = mpsc::channel(1);
    let deadline_exceeded = Arc::new(AtomicBool::new(false));
    let producer_deadline_exceeded = Arc::clone(&deadline_exceeded);
    tokio::spawn(async move {
        let _admission = body.admission;
        let send_all = async {
            for chunk in body.bytes.chunks(BLOB_CHUNK_BYTES) {
                if sender
                    .send(GetBlobResponse {
                        data: chunk.to_vec(),
                    })
                    .await
                    .is_err()
                {
                    return;
                }
            }
        };
        if tokio::time::timeout_at(deadline, send_all).await.is_err() {
            producer_deadline_exceeded.store(true, Ordering::Release);
        }
    });
    Box::pin(BlobStreamState {
        receiver,
        deadline_exceeded,
        terminal_emitted: false,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::Semaphore;
    use tonic::{Code, codegen::tokio_stream::StreamExt as _};

    use super::{BLOB_CHUNK_BYTES, BlobBody, blob_stream};
    use crate::source_service::SourceAdmission;

    #[test]
    fn backpressured_blob_stream_releases_admission_and_reports_deadline()
    -> Result<(), Box<dyn std::error::Error>> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let slots = Arc::new(Semaphore::new(1));
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(5);
                let mut stream = blob_stream(
                    BlobBody::new(
                        Arc::from(vec![1_u8; BLOB_CHUNK_BYTES * 3]),
                        SourceAdmission::try_acquire(Arc::clone(&slots))?,
                    ),
                    deadline,
                );
                tokio::time::sleep_until(deadline + std::time::Duration::from_millis(1)).await;

                let mut deadline_error = None;
                while let Some(result) = stream.next().await {
                    if let Err(error) = result {
                        deadline_error = Some(error);
                        break;
                    }
                }
                let error = deadline_error.ok_or("expired stream omitted its terminal status")?;

                assert_eq!(error.code(), Code::DeadlineExceeded);
                assert_eq!(slots.available_permits(), 1);
                Ok(())
            })
    }

    #[test]
    fn cancelled_blob_stream_releases_backpressured_admission()
    -> Result<(), Box<dyn std::error::Error>> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let slots = Arc::new(Semaphore::new(1));
                let bytes = Arc::from(vec![1_u8; BLOB_CHUNK_BYTES * 3]);
                let mut stream = blob_stream(
                    BlobBody::new(bytes, SourceAdmission::try_acquire(Arc::clone(&slots))?),
                    tokio::time::Instant::now() + std::time::Duration::from_secs(5),
                );
                let first = stream
                    .next()
                    .await
                    .ok_or("stream omitted its first chunk")??;
                assert_eq!(first.data.len(), BLOB_CHUNK_BYTES);
                assert_eq!(slots.available_permits(), 0);

                drop(stream);
                tokio::task::yield_now().await;

                assert_eq!(slots.available_permits(), 1);
                Ok(())
            })
    }
}
