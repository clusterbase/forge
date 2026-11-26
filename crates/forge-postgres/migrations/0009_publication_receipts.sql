CREATE TABLE publication_receipts (
    repository_id UUID NOT NULL,
    generation BIGINT NOT NULL,
    publication_attempt_id UUID NOT NULL,
    actor_id UUID NOT NULL REFERENCES actors (id),
    published_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (repository_id, publication_attempt_id),
    UNIQUE (repository_id, generation),
    FOREIGN KEY (repository_id, generation, publication_attempt_id)
        REFERENCES publication_generations (
            repository_id,
            generation,
            publication_attempt_id
        ) ON DELETE CASCADE
);

CREATE TABLE publication_receipt_refs (
    repository_id UUID NOT NULL,
    publication_attempt_id UUID NOT NULL,
    name TEXT NOT NULL CHECK (name <> '' AND octet_length(name) <= 1024),
    previous_object_id BYTEA,
    new_object_id BYTEA NOT NULL,
    PRIMARY KEY (repository_id, publication_attempt_id, name),
    FOREIGN KEY (repository_id, publication_attempt_id)
        REFERENCES publication_receipts (repository_id, publication_attempt_id)
        ON DELETE CASCADE,
    CHECK (previous_object_id IS NULL OR octet_length(previous_object_id) = 20),
    CHECK (octet_length(new_object_id) = 20)
);
