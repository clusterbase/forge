CREATE TABLE issue_state_changes (
    actor_id UUID NOT NULL REFERENCES actors (id),
    idempotency_key UUID NOT NULL,
    issue_id UUID NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
    previous_state TEXT NOT NULL CHECK (previous_state IN ('open', 'closed')),
    new_state TEXT NOT NULL CHECK (new_state IN ('open', 'closed')),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (actor_id, idempotency_key)
);
