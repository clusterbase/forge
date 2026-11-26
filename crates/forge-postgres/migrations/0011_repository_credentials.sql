ALTER TABLE credentials
    ADD COLUMN repository_id UUID;

DELETE FROM credentials;

ALTER TABLE credentials
    ALTER COLUMN repository_id SET NOT NULL,
    ADD CONSTRAINT credentials_repository_id_fkey
        FOREIGN KEY (repository_id) REFERENCES repositories (id) ON DELETE CASCADE;

CREATE INDEX credentials_repository_actor_idx
    ON credentials (repository_id, actor_id);

ALTER TABLE actors
    ADD CONSTRAINT actors_handle_shape CHECK (
        handle ~ '^[a-z0-9]([a-z0-9._-]*[a-z0-9])?$'
    );
