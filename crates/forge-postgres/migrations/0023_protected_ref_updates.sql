CREATE TABLE protected_ref_updates (
    actor_id UUID NOT NULL REFERENCES actors(id),
    idempotency_key UUID NOT NULL,
    repository_id UUID NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    ref_name TEXT NOT NULL,
    required_approvals SMALLINT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (actor_id, idempotency_key),
    CONSTRAINT protected_ref_updates_ref_name_shape CHECK (
        ref_name LIKE 'refs/heads/%' AND octet_length(ref_name) <= 1024
    ),
    CONSTRAINT protected_ref_updates_required_approvals CHECK (
        required_approvals IS NULL OR required_approvals BETWEEN 1 AND 100
    )
);
