use std::{
    future,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use forge_protocol::v1::GetTreeResponse;
use prost::Message as _;
use tokio::sync::Semaphore;
use tonic::Code;

use crate::{
    source_limits::within_deadline,
    source_service::{SourceAdmission, admitted_source_operation, bounded_tree_response},
};

struct DropMarker(Arc<AtomicBool>);

impl Drop for DropMarker {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[test]
fn oversized_tree_response_is_rejected_before_transport_encoding() {
    let response = GetTreeResponse {
        commit_id: "a".to_owned(),
        ..GetTreeResponse::default()
    };
    let error = bounded_tree_response(response, 0).err();
    assert_eq!(
        error.map(|status| status.code()),
        Some(Code::ResourceExhausted)
    );
}

#[test]
fn tree_response_accepts_exactly_the_transport_bound() {
    let response = GetTreeResponse {
        commit_id: "a".to_owned(),
        ..GetTreeResponse::default()
    };
    let maximum = response.encoded_len();
    assert!(bounded_tree_response(response, maximum).is_ok());
}

#[test]
fn exhausted_source_capacity_rejects_before_starting_the_operation()
-> Result<(), Box<dyn std::error::Error>> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let slots = Arc::new(Semaphore::new(1));
            let _occupied = SourceAdmission::try_acquire(Arc::clone(&slots))?;
            let started = Arc::new(AtomicBool::new(false));
            let operation_started = Arc::clone(&started);
            let error = admitted_source_operation(slots, move |_admission| async move {
                operation_started.store(true, Ordering::Release);
                Ok(())
            })
            .await
            .err()
            .ok_or("source operation started without capacity")?;
            assert_eq!(error.code(), Code::ResourceExhausted);
            assert!(!started.load(Ordering::Acquire));
            Ok(())
        })
}

#[test]
fn source_admission_and_deadline_bound_cancelled_operations()
-> Result<(), Box<dyn std::error::Error>> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let slots = Arc::new(Semaphore::new(1));
            let admission = SourceAdmission::try_acquire(Arc::clone(&slots))?;
            assert_eq!(slots.available_permits(), 0);
            let error = SourceAdmission::try_acquire(Arc::clone(&slots))
                .err()
                .ok_or("second source query was admitted")?;
            assert_eq!(error.code(), Code::ResourceExhausted);

            let dropped = Arc::new(AtomicBool::new(false));
            let marker = DropMarker(Arc::clone(&dropped));
            let operation = async move {
                let _admission = admission;
                let _marker = marker;
                future::pending::<Result<(), tonic::Status>>().await
            };
            let error = within_deadline(Duration::ZERO, operation)
                .await
                .err()
                .ok_or("pending source query escaped its deadline")?;
            assert_eq!(error.code(), Code::DeadlineExceeded);
            assert!(dropped.load(Ordering::Acquire));
            assert_eq!(slots.available_permits(), 1);
            Ok(())
        })
}
