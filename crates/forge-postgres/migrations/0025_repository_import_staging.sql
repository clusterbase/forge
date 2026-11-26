ALTER TABLE publication_attempts
    ADD COLUMN attempt_kind TEXT NOT NULL DEFAULT 'push'
        CHECK (attempt_kind IN ('push', 'import')),
    ADD COLUMN actor_id UUID REFERENCES actors (id),
    ADD CONSTRAINT publication_attempts_import_actor CHECK (
        (attempt_kind = 'push' AND actor_id IS NULL)
        OR (attempt_kind = 'import' AND actor_id IS NOT NULL)
    ),
    ADD CONSTRAINT publication_attempts_kind_identity
        UNIQUE (repository_id, id, attempt_kind);

ALTER TABLE publication_attempts
    DROP CONSTRAINT publication_attempts_state_check,
    DROP CONSTRAINT publication_attempts_state_completion,
    ADD CONSTRAINT publication_attempts_state_check CHECK (
        state IN ('active', 'sealed', 'published', 'failed')
    ),
    ADD CONSTRAINT publication_attempts_state_completion CHECK (
        (
            state IN ('active', 'sealed')
            AND completed_at IS NULL
            AND lease_expires_at IS NOT NULL
        )
        OR (
            state IN ('published', 'failed')
            AND completed_at IS NOT NULL
            AND lease_expires_at IS NULL
        )
    ),
    ADD CONSTRAINT publication_attempts_sealed_import CHECK (
        state <> 'sealed' OR attempt_kind = 'import'
    );

CREATE UNIQUE INDEX publication_attempts_open_import_idx
    ON publication_attempts (repository_id)
    WHERE attempt_kind = 'import' AND state IN ('active', 'sealed');

CREATE TABLE import_segments (
    repository_id UUID NOT NULL,
    import_attempt_id UUID NOT NULL,
    attempt_kind TEXT NOT NULL DEFAULT 'import' CHECK (attempt_kind = 'import'),
    position SMALLINT NOT NULL CHECK (position BETWEEN 0 AND 127),
    segment_id UUID NOT NULL,
    object_key TEXT NOT NULL CHECK (
        object_key <> '' AND octet_length(object_key) <= 1024
    ),
    format_version SMALLINT NOT NULL CHECK (format_version > 0),
    byte_length BIGINT NOT NULL CHECK (byte_length BETWEEN 1 AND 67108864),
    checksum BYTEA NOT NULL CHECK (octet_length(checksum) = 32),
    object_count INTEGER NOT NULL CHECK (object_count BETWEEN 1 AND 65536),
    accepted_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (repository_id, import_attempt_id, position),
    UNIQUE (repository_id, import_attempt_id, segment_id),
    UNIQUE (object_key),
    FOREIGN KEY (repository_id, import_attempt_id, attempt_kind)
        REFERENCES publication_attempts (repository_id, id, attempt_kind)
        ON DELETE CASCADE,
    FOREIGN KEY (repository_id, import_attempt_id, object_key)
        REFERENCES publication_uploads (
            repository_id,
            publication_attempt_id,
            object_key
        )
        ON DELETE CASCADE
);

CREATE TABLE import_objects (
    repository_id UUID NOT NULL,
    import_attempt_id UUID NOT NULL,
    segment_position SMALLINT NOT NULL,
    object_format TEXT NOT NULL CHECK (object_format = 'sha1'),
    object_id BYTEA NOT NULL CHECK (octet_length(object_id) = 20),
    byte_offset BIGINT NOT NULL CHECK (byte_offset >= 0),
    byte_length BIGINT NOT NULL CHECK (byte_length >= 0),
    object_kind TEXT NOT NULL CHECK (
        object_kind IN ('blob', 'tree', 'commit', 'tag')
    ),
    PRIMARY KEY (repository_id, import_attempt_id, object_format, object_id),
    FOREIGN KEY (repository_id, import_attempt_id, segment_position)
        REFERENCES import_segments (repository_id, import_attempt_id, position)
        ON DELETE CASCADE
);

CREATE TABLE import_ref_pages (
    repository_id UUID NOT NULL,
    import_attempt_id UUID NOT NULL,
    attempt_kind TEXT NOT NULL DEFAULT 'import' CHECK (attempt_kind = 'import'),
    position SMALLINT NOT NULL CHECK (position BETWEEN 0 AND 255),
    checksum BYTEA NOT NULL CHECK (octet_length(checksum) = 32),
    ref_count SMALLINT NOT NULL CHECK (ref_count BETWEEN 1 AND 256),
    accepted_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (repository_id, import_attempt_id, position),
    FOREIGN KEY (repository_id, import_attempt_id, attempt_kind)
        REFERENCES publication_attempts (repository_id, id, attempt_kind)
        ON DELETE CASCADE
);

CREATE TABLE import_refs (
    repository_id UUID NOT NULL,
    import_attempt_id UUID NOT NULL,
    page_position SMALLINT NOT NULL,
    name TEXT NOT NULL CHECK (
        octet_length(name) BETWEEN 1 AND 1024
        AND (name LIKE 'refs/heads/%' OR name LIKE 'refs/tags/%')
    ),
    object_format TEXT NOT NULL CHECK (object_format = 'sha1'),
    object_id BYTEA NOT NULL CHECK (octet_length(object_id) = 20),
    PRIMARY KEY (repository_id, import_attempt_id, name),
    FOREIGN KEY (repository_id, import_attempt_id, page_position)
        REFERENCES import_ref_pages (repository_id, import_attempt_id, position)
        ON DELETE CASCADE
);
