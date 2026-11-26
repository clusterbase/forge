CREATE TABLE hydra_identities (
    subject TEXT PRIMARY KEY CHECK (
        subject <> '' AND octet_length(subject) <= 255
    ),
    actor_id UUID NOT NULL UNIQUE REFERENCES actors (id) ON DELETE CASCADE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP
);
