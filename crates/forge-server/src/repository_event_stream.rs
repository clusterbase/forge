use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use forge_core::{ActorHandle, RepositoryName};
use forge_postgres::{
    ReadRepositoryEventsError, RepositoryEventBatch, RepositoryEventQuery, read_repository_events,
};
use forge_protocol::v1::{WatchRepositoryEventsRequest, WatchRepositoryEventsResponse};
use tokio::{
    sync::{OwnedSemaphorePermit, mpsc},
    time::{Instant, MissedTickBehavior},
};
use tokio_postgres::Client;
use tonic::{Request, Status};

use super::repository_event_cursor::{
    RepositoryEventCursor, decode_repository_event_cursor, encode_repository_event_cursor,
};
use crate::{
    ControlAuthenticator, repository_audit::event_message,
    repository_event_wakeup::RepositoryEventWakeups, source_limits::client_timeout,
};

const STREAM_BUFFER_ITEMS: usize = 8;
const ACCESS_RECHECK_PERIOD: Duration = Duration::from_secs(30);
const DATABASE_READ_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) type ResponseStream = Pin<
    Box<
        dyn tonic::codegen::tokio_stream::Stream<
                Item = Result<WatchRepositoryEventsResponse, Status>,
            > + Send,
    >,
>;

pub(super) struct WatchContext<'a> {
    pub(super) database: Arc<Client>,
    pub(super) authenticator: &'a ControlAuthenticator,
    pub(super) request: Request<WatchRepositoryEventsRequest>,
    pub(super) cursor_key: [u8; 32],
    pub(super) wakeups: RepositoryEventWakeups,
    pub(super) admission: OwnedSemaphorePermit,
}

pub(super) async fn watch(context: WatchContext<'_>) -> Result<ResponseStream, Status> {
    let (actor_id, deadline) = authenticate_subscription(&context).await?;
    let WatchContext {
        database,
        authenticator: _,
        request,
        cursor_key,
        wakeups,
        admission,
    } = context;
    let request = request.into_inner();
    let owner = ActorHandle::new(request.owner)
        .map_err(|error| Status::invalid_argument(error.to_string()))?;
    let repository = RepositoryName::new(request.name)
        .map_err(|error| Status::invalid_argument(error.to_string()))?;
    let high_water = wakeups.subscribe();
    let shutdown = wakeups.subscribe_shutdown();
    let current = tokio::time::timeout_at(
        bounded_database_deadline(Some(deadline)),
        read_repository_events(
            &database,
            actor_id,
            &owner,
            &repository,
            RepositoryEventQuery {
                after: 0,
                through: None,
                limit: std::num::NonZeroU32::MIN,
            },
        ),
    )
    .await
    .map_err(|_| Status::deadline_exceeded("repository event read timed out"))?
    .map_err(|error| map_error(&error))?;
    let cursor =
        decode_repository_event_cursor(&request.cursor, current.repository_id(), &cursor_key)
            .map_err(|_| Status::invalid_argument("repository event cursor is invalid"))?
            .map_or_else(
                || RepositoryEventCursor::new(current.high_water(), current.high_water()),
                Ok,
            )
            .map_err(|_| Status::internal("repository event checkpoint is invalid"))?;
    if cursor.through() > current.high_water() {
        return Err(Status::invalid_argument(
            "repository event cursor is invalid",
        ));
    }
    let initial_cursor =
        encode_repository_event_cursor(cursor, current.repository_id(), &cursor_key)
            .map_err(|_| Status::internal("repository event cursor could not be encoded"))?;
    let (sender, receiver) = mpsc::channel(STREAM_BUFFER_ITEMS);
    sender
        .try_send(Ok(WatchRepositoryEventsResponse {
            cursor: initial_cursor,
            event: None,
        }))
        .map_err(|_| Status::internal("repository event stream could not start"))?;
    tokio::spawn(run_stream(StreamTask {
        database,
        actor_id,
        owner,
        repository,
        repository_id: current.repository_id(),
        cursor,
        cursor_key,
        wakeups: high_water,
        shutdown,
        deadline,
        sender,
        _admission: admission,
    }));
    Ok(Box::pin(ReceiverStream {
        receiver,
        deadline: Box::pin(tokio::time::sleep_until(deadline)),
        deadline_reported: false,
    }))
}

async fn authenticate_subscription(
    context: &WatchContext<'_>,
) -> Result<(uuid::Uuid, Instant), Status> {
    let requested_deadline = client_timeout(&context.request)
        .map(deadline_after)
        .transpose()?;
    let authentication_deadline = bounded_database_deadline(requested_deadline);
    let (actor_id, token_lifetime) = tokio::time::timeout_at(
        authentication_deadline,
        context
            .authenticator
            .authenticate_expiring(&context.request, &context.database),
    )
    .await
    .map_err(|_| Status::deadline_exceeded("repository event authorization timed out"))??;
    let token_deadline = deadline_after(token_lifetime)?;
    let deadline =
        requested_deadline.map_or(token_deadline, |requested| requested.min(token_deadline));
    Ok((actor_id, deadline))
}

struct ReceiverStream {
    receiver: mpsc::Receiver<Result<WatchRepositoryEventsResponse, Status>>,
    deadline: Pin<Box<tokio::time::Sleep>>,
    deadline_reported: bool,
}

impl tonic::codegen::tokio_stream::Stream for ReceiverStream {
    type Item = Result<WatchRepositoryEventsResponse, Status>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.deadline_reported {
            return Poll::Ready(None);
        }
        if self.deadline.as_mut().poll(context).is_ready() {
            self.receiver.close();
            self.deadline_reported = true;
            return Poll::Ready(Some(Err(Status::deadline_exceeded(
                "repository event stream deadline exceeded",
            ))));
        }
        self.receiver.poll_recv(context)
    }
}

struct StreamTask {
    database: Arc<Client>,
    actor_id: uuid::Uuid,
    owner: ActorHandle,
    repository: RepositoryName,
    repository_id: uuid::Uuid,
    cursor: RepositoryEventCursor,
    cursor_key: [u8; 32],
    wakeups: tokio::sync::watch::Receiver<u64>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    deadline: Instant,
    sender: mpsc::Sender<Result<WatchRepositoryEventsResponse, Status>>,
    _admission: OwnedSemaphorePermit,
}

async fn run_stream(mut task: StreamTask) {
    if let Err(error) = stream_events(&mut task).await {
        if *task.shutdown.borrow() || error.code() == tonic::Code::DeadlineExceeded {
            return;
        }
        tokio::select! {
            _ = task.sender.send(Err(error)) => {}
            () = task.sender.closed() => {}
            _ = task.shutdown.changed() => {}
            () = tokio::time::sleep_until(task.deadline) => {}
        }
    }
}

async fn stream_events(task: &mut StreamTask) -> Result<(), Status> {
    let mut after = replay_to(task, task.cursor.after(), task.cursor.through()).await?;
    let mut access_check = tokio::time::interval_at(
        Instant::now() + ACCESS_RECHECK_PERIOD,
        ACCESS_RECHECK_PERIOD,
    );
    access_check.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        let batch = read_batch(task, after, None).await?;
        let through = batch.high_water();
        after = emit_batch(task, batch).await?;
        if after < through {
            after = replay_to(task, after, through).await?;
        }
        tokio::select! {
            changed = task.wakeups.changed() => {
                changed.map_err(|_| Status::unavailable("repository event wake-ups stopped"))?;
            }
            _ = access_check.tick() => {}
            () = task.sender.closed() => return Ok(()),
            _ = task.shutdown.changed() => {
                return Ok(());
            }
            () = tokio::time::sleep_until(task.deadline) => {
                return Err(Status::deadline_exceeded("repository event stream deadline exceeded"));
            }
        }
    }
}

async fn replay_to(task: &mut StreamTask, mut after: u64, through: u64) -> Result<u64, Status> {
    loop {
        let batch = read_batch(task, after, Some(through)).await?;
        let caught_up = batch.is_caught_up();
        after = emit_batch(task, batch).await?;
        if caught_up {
            return Ok(after);
        }
    }
}

async fn read_batch(
    task: &mut StreamTask,
    after: u64,
    through: Option<u64>,
) -> Result<RepositoryEventBatch, Status> {
    if *task.shutdown.borrow() {
        return Err(Status::cancelled("server is shutting down"));
    }
    let database = Arc::clone(&task.database);
    let actor_id = task.actor_id;
    let owner = task.owner.clone();
    let repository = task.repository.clone();
    let read = async move {
        read_repository_events(
            &database,
            actor_id,
            &owner,
            &repository,
            RepositoryEventQuery {
                after,
                through,
                limit: std::num::NonZeroU32::new(8)
                    .ok_or_else(|| Status::internal("repository event batch limit is zero"))?,
            },
        )
        .await
        .map_err(|error| map_error(&error))
    };
    tokio::select! {
        biased;
        () = task.sender.closed() => {
            Err(Status::cancelled("repository event stream disconnected"))
        }
        _ = task.shutdown.changed() => {
            Err(Status::cancelled("server is shutting down"))
        }
        () = tokio::time::sleep_until(task.deadline) => {
            Err(Status::deadline_exceeded("repository event stream deadline exceeded"))
        }
        result = tokio::time::timeout(DATABASE_READ_TIMEOUT, read) => {
            result.map_err(|_| Status::deadline_exceeded("repository event read timed out"))?
        }
    }
}

async fn emit_batch(task: &mut StreamTask, batch: RepositoryEventBatch) -> Result<u64, Status> {
    for event in batch.events() {
        let cursor = RepositoryEventCursor::new(event.sequence(), batch.high_water())
            .map_err(|_| Status::data_loss("repository event position is invalid"))?;
        let cursor =
            encode_repository_event_cursor(cursor, task.repository_id, &task.cursor_key)
                .map_err(|_| Status::internal("repository event cursor could not be encoded"))?;
        let response = Ok(WatchRepositoryEventsResponse {
            cursor,
            event: Some(event_message(event)),
        });
        tokio::select! {
            biased;
            result = task.sender.send(response) => {
                result.map_err(|_| {
                    Status::cancelled("repository event stream disconnected")
                })?;
            }
            _ = task.shutdown.changed() => {
                return Err(Status::cancelled("server is shutting down"));
            }
            () = tokio::time::sleep_until(task.deadline) => {
                return Err(Status::deadline_exceeded("repository event stream deadline exceeded"));
            }
        }
    }
    Ok(batch.resume_after())
}

fn deadline_after(duration: Duration) -> Result<Instant, Status> {
    Instant::now()
        .checked_add(duration)
        .ok_or_else(|| Status::invalid_argument("repository event stream deadline is invalid"))
}

fn bounded_database_deadline(deadline: Option<Instant>) -> Instant {
    let database_deadline = Instant::now() + DATABASE_READ_TIMEOUT;
    deadline.map_or(database_deadline, |deadline| {
        deadline.min(database_deadline)
    })
}

fn map_error(error: &ReadRepositoryEventsError) -> Status {
    match error {
        ReadRepositoryEventsError::PermissionDenied => {
            Status::not_found("repository was not found")
        }
        ReadRepositoryEventsError::InvalidCursor => {
            Status::invalid_argument("repository event cursor is invalid")
        }
        ReadRepositoryEventsError::LimitExceeded { .. } => {
            Status::internal("repository event batch bound is invalid")
        }
        ReadRepositoryEventsError::InvalidStoredMetadata => {
            Status::data_loss("stored repository event metadata is invalid")
        }
        ReadRepositoryEventsError::Database(_) => {
            Status::unavailable("repository events could not be read")
        }
    }
}
