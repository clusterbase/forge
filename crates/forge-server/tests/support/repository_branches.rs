use std::{error::Error, net::SocketAddr, time::Duration};

use forge_protocol::v1::{
    ListBranchesRequest, ListBranchesResponse, repository_service_client::RepositoryServiceClient,
};
use prost::Message;
use tonic::{Code, Request, metadata::MetadataValue, transport::Channel};
use uuid::Uuid;

use super::grpc_web_support::grpc_web_unary;

pub(super) struct Contract<'a> {
    pub database: &'a tokio_postgres::Client,
    pub client: &'a mut RepositoryServiceClient<Channel>,
    pub address: SocketAddr,
    pub token: &'a str,
    pub unauthorized_token: &'a str,
    pub read_only_token: &'a str,
    pub repository_id: Uuid,
    pub publication_attempt_id: Uuid,
}

pub(super) async fn prove(contract: Contract<'_>) -> Result<(), Box<dyn Error + Send + Sync>> {
    let Contract {
        database,
        client,
        address,
        token,
        unauthorized_token,
        read_only_token,
        repository_id,
        publication_attempt_id,
    } = contract;
    let empty = client
        .list_branches(request(token, 25, "")?)
        .await?
        .into_inner();
    assert!(empty.branches.is_empty());
    assert!(empty.next_page_token.is_empty());
    prove_rejections(client, token, unauthorized_token).await?;

    seed_heads(database, repository_id, publication_attempt_id).await?;
    let first = client
        .list_branches(request(token, 2, "")?)
        .await?
        .into_inner();
    assert_eq!(first.branches.len(), 2);
    assert_eq!(first.branches[0].ref_name, "refs/heads/alpha");
    assert_eq!(first.branches[1].ref_name, "refs/heads/feature/zeta");
    assert!(!first.next_page_token.is_empty());
    let second = client
        .list_branches(request(token, 2, &first.next_page_token)?)
        .await?
        .into_inner();
    assert_eq!(second.branches.len(), 1);
    assert_eq!(second.branches[0].ref_name, "refs/heads/main");
    assert_eq!(
        second.branches[0].head_commit_id,
        "1414141414141414141414141414141414141414"
    );
    assert_eq!(second.branches[0].generation, 1);
    assert!(second.branches[0].is_default);
    assert!(second.next_page_token.is_empty());

    let web = grpc_web(address, token).await?;
    assert_eq!(web.branches.len(), 3);
    assert_eq!(web.branches[2].ref_name, "refs/heads/main");
    assert!(web.branches[2].is_default);
    let promoted = database
        .execute(
            "UPDATE repository_permissions SET permission = 'write' \
             WHERE repository_id = $1 AND permission = 'read'",
            &[&repository_id],
        )
        .await?;
    assert_eq!(promoted, 1);
    super::protected_ref_policy::prove(client, address, token, read_only_token).await?;
    Ok(())
}

async fn prove_rejections(
    client: &mut RepositoryServiceClient<Channel>,
    token: &str,
    unauthorized_token: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let Err(hidden) = client
        .list_branches(request(unauthorized_token, 25, "")?)
        .await
    else {
        return Err("repository branches were exposed without read access".into());
    };
    assert_eq!(hidden.code(), Code::NotFound);
    let Err(invalid_token) = client
        .list_branches(request(token, 25, "not-base64!")?)
        .await
    else {
        return Err("invalid branch page token was accepted".into());
    };
    assert_eq!(invalid_token.code(), Code::InvalidArgument);
    let Err(oversized_page) = client.list_branches(request(token, 101, "")?).await else {
        return Err("oversized branch page was accepted".into());
    };
    assert_eq!(oversized_page.code(), Code::InvalidArgument);
    Ok(())
}

fn request(
    token: &str,
    page_size: u32,
    page_token: &str,
) -> Result<Request<ListBranchesRequest>, Box<dyn Error + Send + Sync>> {
    let mut request = Request::new(ListBranchesRequest {
        owner: "creator".to_owned(),
        name: "project".to_owned(),
        page_size,
        page_token: page_token.to_owned(),
    });
    request.set_timeout(Duration::from_secs(5));
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(request)
}

async fn grpc_web(
    address: SocketAddr,
    token: &str,
) -> Result<ListBranchesResponse, Box<dyn Error + Send + Sync>> {
    let message = ListBranchesRequest {
        owner: "creator".to_owned(),
        name: "project".to_owned(),
        page_size: 25,
        page_token: String::new(),
    }
    .encode_to_vec();
    grpc_web_unary(
        address,
        "forge.v1.RepositoryService",
        "ListBranches",
        token,
        message,
    )
    .await
}

async fn seed_heads(
    client: &tokio_postgres::Client,
    repository_id: Uuid,
    publication_attempt_id: Uuid,
) -> Result<(), tokio_postgres::Error> {
    let segment_id = Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0141);
    client
        .execute(
            "INSERT INTO segments \
             (repository_id, id, generation, publication_attempt_id, object_key, \
              format_version, byte_length, checksum) \
             VALUES ($1, $2, 1, $3, 'branch-list/segment', 1, 1, \
                     decode(repeat('15', 32), 'hex'))",
            &[&repository_id, &segment_id, &publication_attempt_id],
        )
        .await?;
    client
        .execute(
            "INSERT INTO object_locations \
             (repository_id, object_format, object_id, segment_id, byte_offset, \
              byte_length, object_kind) \
             VALUES ($1, 'sha1', decode(repeat('14', 20), 'hex'), $2, 0, 1, 'commit')",
            &[&repository_id, &segment_id],
        )
        .await?;
    client
        .execute(
            "INSERT INTO repository_refs \
             (repository_id, name, object_format, object_id, generation) VALUES \
             ($1, 'refs/heads/main', 'sha1', decode(repeat('14', 20), 'hex'), 1), \
             ($1, 'refs/heads/feature/zeta', 'sha1', decode(repeat('14', 20), 'hex'), 1), \
             ($1, 'refs/heads/alpha', 'sha1', decode(repeat('14', 20), 'hex'), 1), \
             ($1, 'refs/tags/v1', 'sha1', decode(repeat('14', 20), 'hex'), 1)",
            &[&repository_id],
        )
        .await?;
    Ok(())
}
