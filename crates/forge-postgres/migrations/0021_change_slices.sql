CREATE TABLE change_slices (
    repository_id UUID NOT NULL,
    parent_change_id UUID NOT NULL,
    slice_change_id UUID NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('required', 'informational')),
    PRIMARY KEY (parent_change_id, slice_change_id),
    UNIQUE (slice_change_id),
    FOREIGN KEY (parent_change_id, repository_id)
        REFERENCES changes (id, repository_id) ON DELETE CASCADE,
    FOREIGN KEY (slice_change_id, repository_id)
        REFERENCES changes (id, repository_id) ON DELETE CASCADE,
    CHECK (parent_change_id <> slice_change_id)
);

CREATE TABLE change_slice_updates (
    actor_id UUID NOT NULL REFERENCES actors (id),
    idempotency_key UUID NOT NULL,
    repository_id UUID NOT NULL REFERENCES repositories (id) ON DELETE CASCADE,
    parent_change_id UUID NOT NULL,
    parent_change_number BIGINT NOT NULL CHECK (parent_change_number > 0),
    slice_numbers BIGINT[] NOT NULL CHECK (
        cardinality(slice_numbers) <= 100 AND 0 < ALL(slice_numbers)
    ),
    slice_kinds TEXT[] NOT NULL CHECK (
        cardinality(slice_kinds) = cardinality(slice_numbers)
        AND slice_kinds <@ ARRAY['required', 'informational']::TEXT[]
    ),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (actor_id, idempotency_key),
    FOREIGN KEY (parent_change_id, repository_id)
        REFERENCES changes (id, repository_id) ON DELETE CASCADE
);
