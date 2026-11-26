CREATE TABLE repository_creation_requests (
    actor_id UUID NOT NULL REFERENCES actors (id) ON DELETE CASCADE,
    idempotency_key UUID NOT NULL,
    repository_id UUID NOT NULL UNIQUE,
    default_ref_name TEXT NOT NULL CHECK (
        default_ref_name LIKE 'refs/heads/%'
        AND octet_length(default_ref_name) <= 1024
    ),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (actor_id, idempotency_key),
    FOREIGN KEY (repository_id) REFERENCES repositories (id)
        DEFERRABLE INITIALLY DEFERRED
);
