CREATE TABLE issue_comments (
    sequence BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id UUID NOT NULL UNIQUE,
    issue_id UUID NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
    author_actor_id UUID NOT NULL REFERENCES actors (id),
    idempotency_key UUID NOT NULL,
    body TEXT NOT NULL CHECK (octet_length(body) BETWEEN 1 AND 65536),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE (author_actor_id, idempotency_key)
);

CREATE INDEX issue_comments_issue_sequence_idx
    ON issue_comments (issue_id, sequence);
