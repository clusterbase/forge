use tokio_postgres::GenericClient;
use uuid::Uuid;

use super::LandChangeError;

pub(super) async fn ensure_protected_ref_reviews(
    database: &(impl GenericClient + Sync),
    repository_id: Uuid,
    ref_name: &str,
    change_id: Uuid,
    revision_number: i64,
) -> Result<(), LandChangeError> {
    let row = database
        .query_opt(
            "SELECT policy.required_approvals, review_state.approvals, review_state.blocked \
             FROM protected_refs AS policy \
             JOIN LATERAL ( \
               SELECT COUNT(*) FILTER (WHERE decision = 'approve') AS approvals, \
                 COALESCE(BOOL_OR(decision = 'request_changes'), FALSE) AS blocked \
               FROM ( \
                 SELECT DISTINCT ON (reviewer_actor_id) decision \
                 FROM change_reviews \
                 WHERE change_id = $3 AND revision_number = $4 \
                   AND decision IN ('approve', 'request_changes') \
                 ORDER BY reviewer_actor_id, sequence DESC \
               ) AS latest_decisions \
             ) AS review_state ON TRUE \
             WHERE policy.repository_id = $1 AND policy.ref_name = $2",
            &[&repository_id, &ref_name, &change_id, &revision_number],
        )
        .await?;
    let Some(row) = row else {
        return Ok(());
    };
    let required: i16 = row.try_get(0)?;
    let approvals: i64 = row.try_get(1)?;
    let blocked: bool = row.try_get(2)?;
    if blocked || approvals < i64::from(required) {
        return Err(LandChangeError::ProtectedRefReviewRequired);
    }
    Ok(())
}

pub(super) async fn ensure_required_slices_approved(
    database: &(impl GenericClient + Sync),
    parent_change_id: Uuid,
) -> Result<(), LandChangeError> {
    let blocked: bool = database
        .query_one(
            "SELECT EXISTS( \
               SELECT 1 FROM change_slices AS slice \
               JOIN changes AS child ON child.id = slice.slice_change_id \
               JOIN LATERAL ( \
                 SELECT number FROM change_revisions \
                 WHERE change_id = child.id ORDER BY number DESC LIMIT 1 \
               ) AS revision ON TRUE \
               JOIN LATERAL ( \
                 SELECT COALESCE(BOOL_OR(decision = 'approve'), FALSE) AS approved, \
                   COALESCE(BOOL_OR(decision = 'request_changes'), FALSE) AS blocked \
                 FROM ( \
                   SELECT DISTINCT ON (reviewer_actor_id) decision \
                   FROM change_reviews \
                   WHERE change_id = child.id AND revision_number = revision.number \
                     AND decision IN ('approve', 'request_changes') \
                   ORDER BY reviewer_actor_id, sequence DESC \
                 ) AS latest_decisions \
               ) AS review_state ON TRUE \
               WHERE slice.parent_change_id = $1 AND slice.kind = 'required' \
                 AND (child.state <> 'open' OR NOT review_state.approved \
                      OR review_state.blocked) \
             )",
            &[&parent_change_id],
        )
        .await?
        .try_get(0)?;
    if blocked {
        return Err(LandChangeError::RequiredSlicesNotApproved);
    }
    Ok(())
}
