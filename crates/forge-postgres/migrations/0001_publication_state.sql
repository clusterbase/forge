CREATE TABLE repositories (
    id UUID PRIMARY KEY,
    object_format TEXT NOT NULL CHECK (object_format = 'sha1'),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE (id, object_format)
);

CREATE TABLE publication_attempts (
    id UUID PRIMARY KEY,
    repository_id UUID NOT NULL REFERENCES repositories (id) ON DELETE CASCADE,
    state TEXT NOT NULL CHECK (state IN ('active', 'published', 'failed')),
    upload_key_prefix TEXT NOT NULL CHECK (upload_key_prefix <> ''),
    command_checksum BYTEA NOT NULL CHECK (octet_length(command_checksum) = 32),
    started_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    completed_at TIMESTAMPTZ,
    UNIQUE (repository_id, id),
    UNIQUE (repository_id, id, state),
    CONSTRAINT publication_attempts_state_completion CHECK (
        (state = 'active' AND completed_at IS NULL)
        OR (state IN ('published', 'failed') AND completed_at IS NOT NULL)
    )
);

CREATE TABLE publication_generations (
    repository_id UUID NOT NULL REFERENCES repositories (id) ON DELETE CASCADE,
    generation BIGINT NOT NULL CHECK (generation > 0),
    publication_attempt_id UUID NOT NULL,
    publication_attempt_state TEXT NOT NULL DEFAULT 'published'
        CHECK (publication_attempt_state = 'published'),
    published_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    CONSTRAINT publication_generations_identity PRIMARY KEY (repository_id, generation),
    UNIQUE (repository_id, publication_attempt_id),
    UNIQUE (repository_id, generation, publication_attempt_id),
    CONSTRAINT publication_generations_published_attempt FOREIGN KEY (
        repository_id,
        publication_attempt_id,
        publication_attempt_state
    ) REFERENCES publication_attempts (repository_id, id, state)
);

CREATE TABLE segments (
    repository_id UUID NOT NULL,
    id UUID NOT NULL,
    generation BIGINT NOT NULL,
    publication_attempt_id UUID NOT NULL,
    object_key TEXT NOT NULL CHECK (object_key <> ''),
    format_version INTEGER NOT NULL CHECK (format_version > 0),
    byte_length BIGINT NOT NULL CHECK (byte_length > 0),
    checksum BYTEA NOT NULL CHECK (octet_length(checksum) = 32),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (repository_id, id),
    UNIQUE (object_key),
    FOREIGN KEY (repository_id, generation, publication_attempt_id)
        REFERENCES publication_generations (
            repository_id,
            generation,
            publication_attempt_id
        ) ON DELETE CASCADE
);

CREATE TABLE object_locations (
    repository_id UUID NOT NULL,
    object_format TEXT NOT NULL,
    object_id BYTEA NOT NULL,
    segment_id UUID NOT NULL,
    byte_offset BIGINT NOT NULL CHECK (byte_offset >= 0),
    byte_length BIGINT NOT NULL CHECK (byte_length > 0),
    object_kind TEXT NOT NULL CHECK (object_kind IN ('blob', 'tree', 'commit', 'tag')),
    PRIMARY KEY (repository_id, object_format, object_id),
    FOREIGN KEY (repository_id, object_format)
        REFERENCES repositories (id, object_format) ON DELETE CASCADE,
    FOREIGN KEY (repository_id, segment_id)
        REFERENCES segments (repository_id, id) ON DELETE CASCADE,
    CONSTRAINT object_locations_object_id_shape CHECK (
        object_format = 'sha1' AND octet_length(object_id) = 20
    )
);

CREATE TABLE repository_refs (
    repository_id UUID NOT NULL,
    name TEXT NOT NULL CHECK (name <> '' AND octet_length(name) <= 1024),
    object_format TEXT NOT NULL,
    object_id BYTEA NOT NULL,
    generation BIGINT NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (repository_id, name),
    FOREIGN KEY (repository_id, object_format)
        REFERENCES repositories (id, object_format) ON DELETE CASCADE,
    CONSTRAINT repository_refs_generation FOREIGN KEY (repository_id, generation)
        REFERENCES publication_generations (repository_id, generation),
    CONSTRAINT repository_refs_object_location FOREIGN KEY (
        repository_id,
        object_format,
        object_id
    )
        REFERENCES object_locations (repository_id, object_format, object_id),
    CHECK (object_format = 'sha1' AND octet_length(object_id) = 20)
);

CREATE FUNCTION compare_and_swap_ref(
    p_repository_id UUID,
    p_name TEXT,
    p_expected_object_id BYTEA,
    p_new_object_id BYTEA,
    p_generation BIGINT
) RETURNS BOOLEAN
LANGUAGE SQL
AS $$
    WITH repository AS (
        SELECT object_format
        FROM repositories
        WHERE id = p_repository_id
    ), changed AS (
        INSERT INTO repository_refs (
            repository_id,
            name,
            object_format,
            object_id,
            generation
        )
        SELECT
            p_repository_id,
            p_name,
            repository.object_format,
            p_new_object_id,
            p_generation
        FROM repository
        WHERE p_expected_object_id IS NULL
            OR EXISTS (
                SELECT 1
                FROM repository_refs
                WHERE repository_id = p_repository_id
                    AND name = p_name
                    AND object_id = p_expected_object_id
            )
        ON CONFLICT (repository_id, name) DO UPDATE
        SET object_id = EXCLUDED.object_id,
            generation = EXCLUDED.generation,
            updated_at = CURRENT_TIMESTAMP
        WHERE repository_refs.object_id = p_expected_object_id
        RETURNING 1
    )
    SELECT EXISTS (SELECT 1 FROM changed)
$$;
