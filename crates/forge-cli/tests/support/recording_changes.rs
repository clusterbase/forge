//! Transport fixture for CLI change commands.
use super::*;
use forge_protocol::v1::{SetChangeStateRequest, SetChangeStateResponse};

#[derive(Clone, Default)]
pub(super) struct RecordingChangeService {
    pub(super) states: Arc<tokio::sync::Mutex<Vec<SetChangeStateRequest>>>,
    pub(super) creates: Arc<tokio::sync::Mutex<Vec<CreateChangeRequest>>>,
    pub(super) lists: Arc<tokio::sync::Mutex<Vec<ListChangesRequest>>>,
    pub(super) merges: Arc<tokio::sync::Mutex<Vec<MergeChangeRequest>>>,
    pub(super) stacks: Arc<tokio::sync::Mutex<Vec<SetChangeDependenciesRequest>>>,
    pub(super) slices: Arc<tokio::sync::Mutex<Vec<SetChangeSlicesRequest>>>,
    pub(super) reviews: Arc<tokio::sync::Mutex<Vec<CreateChangeReviewRequest>>>,
    pub(super) review_lists: Arc<tokio::sync::Mutex<Vec<ListChangeReviewsRequest>>>,
}

#[tonic::async_trait]
impl ChangeService for RecordingChangeService {
    async fn set_change_state(
        &self,
        request: Request<SetChangeStateRequest>,
    ) -> Result<Response<SetChangeStateResponse>, Status> {
        require_auth(&request)?;
        let request = request.into_inner();
        self.states.lock().await.push(request.clone());
        if request.change_number == 99 {
            return Err(Status::failed_precondition(
                "landed changes cannot be closed or reopened",
            ));
        }
        Ok(Response::new(SetChangeStateResponse {
            change_number: request.change_number,
            state: request.state,
        }))
    }

    async fn create_change(
        &self,
        request: Request<CreateChangeRequest>,
    ) -> Result<Response<CreateChangeResponse>, Status> {
        require_auth(&request)?;
        let request = request.into_inner();
        self.creates.lock().await.push(request.clone());
        Ok(Response::new(CreateChangeResponse {
            change: Some(change(&request)),
        }))
    }

    async fn get_change(
        &self,
        request: Request<GetChangeRequest>,
    ) -> Result<Response<GetChangeResponse>, Status> {
        require_auth(&request)?;
        let request = request.into_inner();
        Ok(Response::new(GetChangeResponse {
            change: Some(viewed_change(request.number)),
        }))
    }

    async fn merge_change(
        &self,
        request: Request<MergeChangeRequest>,
    ) -> Result<Response<MergeChangeResponse>, Status> {
        require_auth(&request)?;
        let request = request.into_inner();
        self.merges.lock().await.push(request.clone());
        Ok(Response::new(MergeChangeResponse {
            change_id: "80000000-0000-0000-0000-000000000001".to_owned(),
            repository_id: "10000000-0000-0000-0000-000000000211".to_owned(),
            number: request.number,
            revision_number: 2,
            head_commit_id: "3333333333333333333333333333333333333333".to_owned(),
            generation: 6,
        }))
    }

    async fn set_change_dependencies(
        &self,
        request: Request<SetChangeDependenciesRequest>,
    ) -> Result<Response<SetChangeDependenciesResponse>, Status> {
        require_auth(&request)?;
        let request = request.into_inner();
        self.stacks.lock().await.push(request.clone());
        Ok(Response::new(SetChangeDependenciesResponse {
            number: request.number,
            dependency_numbers: request.dependency_numbers,
        }))
    }

    async fn set_change_slices(
        &self,
        request: Request<SetChangeSlicesRequest>,
    ) -> Result<Response<SetChangeSlicesResponse>, Status> {
        require_auth(&request)?;
        let request = request.into_inner();
        self.slices.lock().await.push(request.clone());
        let mut slices = request.slices;
        slices.sort_unstable_by_key(|slice| slice.number);
        Ok(Response::new(SetChangeSlicesResponse {
            parent_number: request.parent_number,
            slices,
        }))
    }

    async fn list_changes(
        &self,
        request: Request<ListChangesRequest>,
    ) -> Result<Response<ListChangesResponse>, Status> {
        require_auth(&request)?;
        self.lists.lock().await.push(request.into_inner());
        Ok(Response::new(ListChangesResponse {
            changes: vec![
                change_summary(2, "Second \u{202e}change", "refs/heads/feature/\u{2066}two"),
                change_summary(1, "First change", "refs/heads/feature/change"),
            ],
            next_page_token: "1".to_owned(),
        }))
    }

    async fn create_change_review(
        &self,
        request: Request<CreateChangeReviewRequest>,
    ) -> Result<Response<CreateChangeReviewResponse>, Status> {
        require_auth(&request)?;
        let request = request.into_inner();
        self.reviews.lock().await.push(request.clone());
        Ok(Response::new(CreateChangeReviewResponse {
            review: Some(review(
                "90000000-0000-0000-0000-000000000003",
                request.revision_number,
                "reader",
                request.decision,
                &request.body,
                false,
            )),
        }))
    }

    async fn list_change_reviews(
        &self,
        request: Request<ListChangeReviewsRequest>,
    ) -> Result<Response<ListChangeReviewsResponse>, Status> {
        require_auth(&request)?;
        let mut requests = self.review_lists.lock().await;
        requests.push(request.into_inner());
        let current_revision_number = if requests.len() == 1 { 1 } else { 2 };
        drop(requests);
        Ok(Response::new(ListChangeReviewsResponse {
            reviews: vec![
                review(
                    "90000000-0000-0000-0000-000000000002",
                    2,
                    "reviewer",
                    ChangeReviewDecision::RequestChanges.into(),
                    "Fix\u{2066}\u{1b}[2J",
                    true,
                ),
                review(
                    "90000000-0000-0000-0000-000000000001",
                    1,
                    "reader",
                    ChangeReviewDecision::Approve.into(),
                    "",
                    false,
                ),
            ],
            next_page_token: String::new(),
            current_revision_number,
        }))
    }
}
