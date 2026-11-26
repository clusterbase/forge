use tonic::{Request, metadata::MetadataValue};

pub(crate) fn authenticated<T>(
    token: &str,
    message: T,
) -> Result<Request<T>, Box<dyn std::error::Error + Send + Sync>> {
    let mut request = Request::new(message);
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}"))?,
    );
    Ok(request)
}
