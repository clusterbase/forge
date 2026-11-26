CREATE TABLE change_dependencies (
    repository_id UUID NOT NULL,
    change_id UUID NOT NULL,
    dependency_change_id UUID NOT NULL,
    position SMALLINT NOT NULL CHECK (position >= 0 AND position < 100),
    PRIMARY KEY (change_id, dependency_change_id),
    UNIQUE (change_id, position),
    FOREIGN KEY (change_id, repository_id)
        REFERENCES changes (id, repository_id) ON DELETE CASCADE,
    FOREIGN KEY (dependency_change_id, repository_id)
        REFERENCES changes (id, repository_id) ON DELETE CASCADE,
    CHECK (change_id <> dependency_change_id)
);

CREATE INDEX change_dependencies_dependency_idx
    ON change_dependencies (dependency_change_id, change_id);

CREATE TABLE change_dependency_updates (
    actor_id UUID NOT NULL REFERENCES actors (id),
    idempotency_key UUID NOT NULL,
    repository_id UUID NOT NULL REFERENCES repositories (id) ON DELETE CASCADE,
    change_id UUID NOT NULL,
    change_number BIGINT NOT NULL CHECK (change_number > 0),
    dependency_numbers BIGINT[] NOT NULL CHECK (cardinality(dependency_numbers) <= 100),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (actor_id, idempotency_key),
    FOREIGN KEY (change_id, repository_id)
        REFERENCES changes (id, repository_id) ON DELETE CASCADE
);
