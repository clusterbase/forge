CREATE TABLE actors (
    id UUID PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('human', 'service')),
    handle TEXT NOT NULL UNIQUE CHECK (
        handle <> '' AND octet_length(handle) <= 255
    ),
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE credentials (
    id UUID PRIMARY KEY,
    actor_id UUID NOT NULL REFERENCES actors (id) ON DELETE CASCADE,
    token_digest BYTEA NOT NULL UNIQUE CHECK (octet_length(token_digest) = 32),
    issued_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    expires_at TIMESTAMPTZ NOT NULL,
    revoked_at TIMESTAMPTZ,
    CHECK (expires_at > issued_at),
    CHECK (revoked_at IS NULL OR revoked_at >= issued_at)
);

CREATE TABLE repository_permissions (
    repository_id UUID NOT NULL REFERENCES repositories (id) ON DELETE CASCADE,
    actor_id UUID NOT NULL REFERENCES actors (id) ON DELETE CASCADE,
    permission TEXT NOT NULL CHECK (permission IN ('read', 'write')),
    granted_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (repository_id, actor_id)
);
