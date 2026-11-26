CREATE TABLE issue_counters (
    repository_id UUID PRIMARY KEY REFERENCES repositories (id) ON DELETE CASCADE,
    next_number BIGINT NOT NULL DEFAULT 1 CHECK (next_number > 0)
);

CREATE TABLE issues (
    id UUID PRIMARY KEY,
    repository_id UUID NOT NULL REFERENCES repositories (id) ON DELETE CASCADE,
    number BIGINT NOT NULL CHECK (number > 0),
    author_actor_id UUID NOT NULL REFERENCES actors (id),
    idempotency_key UUID NOT NULL,
    title TEXT NOT NULL CHECK (octet_length(title) BETWEEN 1 AND 256),
    body TEXT NOT NULL CHECK (octet_length(body) <= 65536),
    state TEXT NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'closed')),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE (repository_id, number),
    UNIQUE (author_actor_id, idempotency_key)
);

CREATE INDEX issues_repository_state_number_idx
    ON issues (repository_id, state, number DESC);
