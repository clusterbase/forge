use std::{error::Error, net::SocketAddr};

use forge_protocol::v1::{
    GetRepositoryEventCheckpointRequest, GetRepositoryEventCheckpointResponse,
    ListRepositoriesRequest, ListRepositoriesResponse, ListRepositoryAuditEventsRequest,
    ListRepositoryAuditEventsResponse, WatchRepositoryEventsRequest, WatchRepositoryEventsResponse,
};
use prost::Message;

use super::grpc_web_stream_support::{grpc_web_server_stream, grpc_web_server_stream_status};
use super::grpc_web_support::grpc_web_unary;

pub(crate) async fn list_repositories(
    address: SocketAddr,
    token: &str,
) -> Result<ListRepositoriesResponse, Box<dyn Error + Send + Sync>> {
    grpc_web_unary(
        address,
        "forge.v1.RepositoryService",
        "ListRepositories",
        token,
        ListRepositoriesRequest {
            page_size: 25,
            page_token: String::new(),
        }
        .encode_to_vec(),
    )
    .await
}

pub(crate) async fn watch_events(
    address: SocketAddr,
    token: &str,
    cursor: &str,
    message_count: usize,
) -> Result<Vec<WatchRepositoryEventsResponse>, Box<dyn Error + Send + Sync>> {
    grpc_web_server_stream(
        address,
        "forge.v1.RepositoryService",
        "WatchRepositoryEvents",
        token,
        WatchRepositoryEventsRequest {
            owner: "creator".to_owned(),
            name: "project".to_owned(),
            cursor: cursor.to_owned(),
        }
        .encode_to_vec(),
        message_count,
    )
    .await
}

pub(crate) async fn watch_status(
    address: SocketAddr,
    token: &str,
    cursor: &str,
) -> Result<u16, Box<dyn Error + Send + Sync>> {
    grpc_web_server_stream_status(
        address,
        "forge.v1.RepositoryService",
        "WatchRepositoryEvents",
        token,
        WatchRepositoryEventsRequest {
            owner: "creator".to_owned(),
            name: "project".to_owned(),
            cursor: cursor.to_owned(),
        }
        .encode_to_vec(),
    )
    .await
}

pub(crate) async fn event_checkpoint(
    address: SocketAddr,
    token: &str,
) -> Result<GetRepositoryEventCheckpointResponse, Box<dyn Error + Send + Sync>> {
    grpc_web_unary(
        address,
        "forge.v1.RepositoryService",
        "GetRepositoryEventCheckpoint",
        token,
        GetRepositoryEventCheckpointRequest {
            owner: "creator".to_owned(),
            name: "project".to_owned(),
        }
        .encode_to_vec(),
    )
    .await
}

pub(crate) async fn list_audit_events(
    address: SocketAddr,
    token: &str,
) -> Result<ListRepositoryAuditEventsResponse, Box<dyn Error + Send + Sync>> {
    grpc_web_unary(
        address,
        "forge.v1.RepositoryService",
        "ListRepositoryAuditEvents",
        token,
        ListRepositoryAuditEventsRequest {
            owner: "creator".to_owned(),
            name: "project".to_owned(),
            page_size: 50,
            page_token: String::new(),
        }
        .encode_to_vec(),
    )
    .await
}
