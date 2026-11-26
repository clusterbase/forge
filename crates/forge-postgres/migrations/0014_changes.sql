CREATE TABLE change_counters (
    repository_id UUID PRIMARY KEY REFERENCES repositories (id) ON DELETE CASCADE,
    next_number BIGINT NOT NULL DEFAULT 1 CHECK (next_number > 0)
);

CREATE TABLE changes (
    id UUID PRIMARY KEY,
    repository_id UUID NOT NULL REFERENCES repositories (id) ON DELETE CASCADE,
    number BIGINT NOT NULL CHECK (number > 0),
    author_actor_id UUID NOT NULL REFERENCES actors (id),
    idempotency_key UUID NOT NULL,
    title TEXT NOT NULL CHECK (octet_length(title) BETWEEN 1 AND 256),
    body TEXT NOT NULL CHECK (octet_length(body) <= 65536),
    requested_base_ref_name TEXT CHECK (
        requested_base_ref_name IS NULL OR (
            requested_base_ref_name LIKE 'refs/heads/%'
            AND octet_length(requested_base_ref_name) <= 1024
        )
    ),
    state TEXT NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'landed', 'closed')),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE (id, repository_id),
    UNIQUE (repository_id, number),
    UNIQUE (author_actor_id, idempotency_key)
);

CREATE TABLE change_revisions (
    change_id UUID NOT NULL,
    repository_id UUID NOT NULL,
    object_format TEXT NOT NULL CHECK (object_format = 'sha1'),
    number BIGINT NOT NULL CHECK (number > 0),
    base_ref_name TEXT NOT NULL CHECK (
        base_ref_name LIKE 'refs/heads/%' AND octet_length(base_ref_name) <= 1024
    ),
    base_commit_id BYTEA NOT NULL CHECK (octet_length(base_commit_id) = 20),
    base_generation BIGINT NOT NULL CHECK (base_generation > 0),
    head_ref_name TEXT NOT NULL CHECK (
        head_ref_name LIKE 'refs/heads/%' AND octet_length(head_ref_name) <= 1024
    ),
    head_commit_id BYTEA NOT NULL CHECK (octet_length(head_commit_id) = 20),
    head_generation BIGINT NOT NULL CHECK (head_generation > 0),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (change_id, number),
    FOREIGN KEY (change_id, repository_id)
        REFERENCES changes (id, repository_id) ON DELETE CASCADE,
    FOREIGN KEY (repository_id, base_generation)
        REFERENCES publication_generations (repository_id, generation),
    FOREIGN KEY (repository_id, head_generation)
        REFERENCES publication_generations (repository_id, generation),
    FOREIGN KEY (repository_id, object_format, base_commit_id)
        REFERENCES object_locations (repository_id, object_format, object_id),
    FOREIGN KEY (repository_id, object_format, head_commit_id)
        REFERENCES object_locations (repository_id, object_format, object_id),
    CHECK (base_ref_name <> head_ref_name),
    CHECK (base_commit_id <> head_commit_id)
);

CREATE TABLE change_issue_links (
    change_id UUID NOT NULL REFERENCES changes (id) ON DELETE CASCADE,
    issue_id UUID NOT NULL REFERENCES issues (id),
    relation TEXT NOT NULL CHECK (relation IN ('relates', 'closes')),
    PRIMARY KEY (change_id, issue_id)
);

CREATE INDEX changes_repository_state_number_idx
    ON changes (repository_id, state, number DESC);
