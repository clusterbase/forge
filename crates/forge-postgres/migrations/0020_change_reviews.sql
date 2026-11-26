CREATE TABLE change_reviews (
    sequence BIGSERIAL PRIMARY KEY,
    id UUID NOT NULL UNIQUE,
    change_id UUID NOT NULL,
    revision_number BIGINT NOT NULL CHECK (revision_number > 0),
    reviewer_actor_id UUID NOT NULL REFERENCES actors (id),
    idempotency_key UUID NOT NULL,
    decision TEXT NOT NULL CHECK (
        decision IN ('comment', 'approve', 'request_changes')
    ),
    body TEXT NOT NULL CHECK (
        octet_length(body) <= 65536
        AND (decision = 'approve' OR octet_length(body) > 0)
    ),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE (reviewer_actor_id, idempotency_key),
    FOREIGN KEY (change_id, revision_number)
        REFERENCES change_revisions (change_id, number) ON DELETE CASCADE
);

CREATE INDEX change_reviews_change_sequence_idx
    ON change_reviews (change_id, sequence);
