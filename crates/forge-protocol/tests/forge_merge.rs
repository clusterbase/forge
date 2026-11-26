//! Forge landing must bind the command to the revision reviewed by its caller.
mod support;
use std::error::Error;

#[test]
fn merge_requires_a_caller_supplied_revision_guard() -> Result<(), Box<dyn Error>> {
    let set = support::descriptor()?;
    let request = set
        .file
        .iter()
        .flat_map(|file| &file.message_type)
        .find(|message| message.name.as_deref() == Some("MergeChangeRequest"))
        .ok_or("merge request missing")?;
    let revision = request
        .field
        .iter()
        .find(|field| field.name.as_deref() == Some("expected_revision_number"))
        .ok_or("merge request must carry the caller's reviewed revision")?;
    assert_eq!(revision.number, Some(5));
    assert_eq!(revision.r#type, Some(4));
    assert_eq!(revision.label, Some(1));
    Ok(())
}
