CREATE TABLE change_landings (
    change_id UUID PRIMARY KEY,
    repository_id UUID NOT NULL,
    revision_number BIGINT NOT NULL CHECK (revision_number > 0),
    actor_id UUID NOT NULL REFERENCES actors (id),
    idempotency_key UUID NOT NULL,
    publication_attempt_id UUID NOT NULL,
    generation BIGINT NOT NULL CHECK (generation > 0),
    landed_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE (actor_id, idempotency_key),
    FOREIGN KEY (change_id, repository_id)
        REFERENCES changes (id, repository_id) ON DELETE CASCADE,
    FOREIGN KEY (change_id, revision_number)
        REFERENCES change_revisions (change_id, number),
    FOREIGN KEY (repository_id, generation, publication_attempt_id)
        REFERENCES publication_generations (
            repository_id,
            generation,
            publication_attempt_id
        )
);
