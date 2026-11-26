ALTER TABLE publication_attempts
    ADD COLUMN lease_expires_at TIMESTAMPTZ;

UPDATE publication_attempts
SET lease_expires_at = CURRENT_TIMESTAMP + INTERVAL '5 minutes'
WHERE state = 'active';

ALTER TABLE publication_attempts
    DROP CONSTRAINT publication_attempts_state_completion,
    ADD CONSTRAINT publication_attempts_state_completion CHECK (
        (state = 'active' AND completed_at IS NULL AND lease_expires_at IS NOT NULL)
        OR (
            state IN ('published', 'failed')
            AND completed_at IS NOT NULL
            AND lease_expires_at IS NULL
        )
    );

CREATE INDEX publication_attempts_active_lease_idx
    ON publication_attempts (lease_expires_at, repository_id, id)
    WHERE state = 'active';

CREATE TABLE publication_uploads (
    repository_id UUID NOT NULL,
    publication_attempt_id UUID NOT NULL,
    object_key TEXT NOT NULL UNIQUE
        CHECK (object_key <> '' AND octet_length(object_key) <= 1024),
    registered_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    quarantined_at TIMESTAMPTZ,
    PRIMARY KEY (repository_id, publication_attempt_id, object_key),
    FOREIGN KEY (repository_id, publication_attempt_id)
        REFERENCES publication_attempts (repository_id, id) ON DELETE CASCADE
);

CREATE INDEX publication_uploads_quarantine_idx
    ON publication_uploads (
        registered_at,
        repository_id,
        publication_attempt_id,
        object_key
    )
    WHERE quarantined_at IS NULL;
