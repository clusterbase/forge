use std::{fmt, future::Future, time::Instant};

use uuid::Uuid;

use crate::telemetry::record_publication_stage;

#[derive(Clone, Copy)]
pub(crate) struct PublicationContext {
    repository: Uuid,
    attempt: Uuid,
    segment: Uuid,
}

impl PublicationContext {
    pub(crate) const fn new(repository_id: Uuid, attempt_id: Uuid, segment_id: Uuid) -> Self {
        Self {
            repository: repository_id,
            attempt: attempt_id,
            segment: segment_id,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum PublicationStage {
    Attempt,
    Validation,
    Protection,
    Upload,
    Verification,
    Commit,
}

impl PublicationStage {
    const fn name(self) -> &'static str {
        match self {
            Self::Attempt => "attempt",
            Self::Validation => "validation",
            Self::Protection => "protection",
            Self::Upload => "upload",
            Self::Verification => "verification",
            Self::Commit => "commit",
        }
    }
}

pub(crate) async fn observe<T, E>(
    context: PublicationContext,
    stage: PublicationStage,
    future: impl Future<Output = Result<T, E>>,
) -> Result<T, E>
where
    E: fmt::Display,
{
    let mut observation = StageObservation::new(context, stage);
    let result = future.await;
    observation.finish(&result);
    result
}

struct StageObservation {
    context: PublicationContext,
    stage: PublicationStage,
    started: Instant,
    finished: bool,
}

impl StageObservation {
    fn new(context: PublicationContext, stage: PublicationStage) -> Self {
        Self {
            context,
            stage,
            started: Instant::now(),
            finished: false,
        }
    }

    fn finish<T, E>(&mut self, result: &Result<T, E>)
    where
        E: fmt::Display,
    {
        match result {
            Ok(_) => self.record_success(),
            Err(error) => self.record_failure(error),
        }
        self.finished = true;
    }

    fn record_success(&self) {
        let elapsed_seconds = self.started.elapsed().as_secs_f64();
        self.record_metrics("success", elapsed_seconds);
        tracing::info!(
            target: "forge::publication",
            repository_id = %self.context.repository,
            publication_attempt_id = %self.context.attempt,
            segment_id = %self.context.segment,
            publication_stage = self.stage.name(),
            outcome = "success",
            elapsed_seconds,
            "publication stage completed"
        );
    }

    fn record_failure(&self, error: &impl fmt::Display) {
        let elapsed_seconds = self.started.elapsed().as_secs_f64();
        self.record_metrics("failure", elapsed_seconds);
        tracing::error!(
            target: "forge::publication",
            repository_id = %self.context.repository,
            publication_attempt_id = %self.context.attempt,
            segment_id = %self.context.segment,
            publication_stage = self.stage.name(),
            outcome = "failure",
            elapsed_seconds,
            error = %error,
            "publication stage failed"
        );
    }

    fn record_metrics(&self, outcome: &'static str, elapsed_seconds: f64) {
        record_publication_stage(self.stage.name(), outcome, elapsed_seconds);
    }
}

impl Drop for StageObservation {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let elapsed_seconds = self.started.elapsed().as_secs_f64();
        self.record_metrics("cancelled", elapsed_seconds);
        tracing::warn!(
            target: "forge::publication",
            repository_id = %self.context.repository,
            publication_attempt_id = %self.context.attempt,
            segment_id = %self.context.segment,
            publication_stage = self.stage.name(),
            outcome = "cancelled",
            elapsed_seconds,
            "publication stage cancelled"
        );
    }
}
