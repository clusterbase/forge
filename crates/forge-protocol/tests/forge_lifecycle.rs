//! PR lifecycle is an explicit retryable operation, not a merge outcome.
mod support;
use std::error::Error;

#[test]
fn lifecycle_carries_an_explicit_state_and_durable_retry_identity() -> Result<(), Box<dyn Error>> {
    let set = support::descriptor()?;
    let messages: Vec<_> = set
        .file
        .iter()
        .flat_map(|file| &file.message_type)
        .collect();
    let request = messages
        .iter()
        .find(|message| message.name.as_deref() == Some("SetChangeStateRequest"))
        .ok_or("PR close/reopen request missing")?;
    let fields: Vec<_> = request
        .field
        .iter()
        .map(|field| (field.name.as_deref(), field.number, field.r#type))
        .collect();
    assert_eq!(
        fields,
        [
            (Some("idempotency_key"), Some(1), Some(9)),
            (Some("owner"), Some(2), Some(9)),
            (Some("repository"), Some(3), Some(9)),
            (Some("change_number"), Some(4), Some(4)),
            (Some("state"), Some(5), Some(14)),
        ]
    );
    let service = set
        .file
        .iter()
        .flat_map(|file| &file.service)
        .find(|service| service.name.as_deref() == Some("ChangeService"))
        .ok_or("change service missing")?;
    let method = service
        .method
        .iter()
        .find(|method| method.name.as_deref() == Some("SetChangeState"))
        .ok_or("PR close/reopen RPC missing")?;
    assert_eq!(
        method.input_type.as_deref(),
        Some(".forge.v1.SetChangeStateRequest")
    );
    assert_eq!(
        method.output_type.as_deref(),
        Some(".forge.v1.SetChangeStateResponse")
    );
    Ok(())
}
