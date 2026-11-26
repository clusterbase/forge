ALTER TABLE repositories
    ADD COLUMN owner_actor_id UUID,
    ADD COLUMN name TEXT;

WITH candidates AS (
    SELECT repository_id, actor_id, 0 AS priority
    FROM repository_creation_requests
    UNION ALL
    SELECT repository_id, actor_id, CASE permission WHEN 'write' THEN 1 ELSE 2 END
    FROM repository_permissions
), owners AS (
    SELECT DISTINCT ON (repository_id) repository_id, actor_id
    FROM candidates
    ORDER BY repository_id, priority, actor_id
)
UPDATE repositories AS repository
SET owner_actor_id = owner.actor_id,
    name = 'repository-' || repository.id::TEXT
FROM owners AS owner
WHERE owner.repository_id = repository.id;

DO $$
DECLARE
    system_actor_id UUID;
    system_actor_handle TEXT;
BEGIN
    IF EXISTS (SELECT 1 FROM repositories WHERE owner_actor_id IS NULL) THEN
        SELECT id
        INTO system_actor_id
        FROM actors
        WHERE kind = 'service' AND handle = 'forge-system';

        IF system_actor_id IS NULL THEN
            system_actor_id := gen_random_uuid();
            system_actor_handle := CASE
                WHEN EXISTS (SELECT 1 FROM actors WHERE handle = 'forge-system')
                    THEN 'forge-system-' || replace(system_actor_id::TEXT, '-', '')
                ELSE 'forge-system'
            END;

            INSERT INTO actors (id, kind, handle)
            VALUES (system_actor_id, 'service', system_actor_handle);
        END IF;

        UPDATE repositories
        SET owner_actor_id = system_actor_id,
            name = 'repository-' || id::TEXT
        WHERE owner_actor_id IS NULL;
    END IF;
END
$$;

ALTER TABLE repositories
    ALTER COLUMN owner_actor_id SET NOT NULL,
    ALTER COLUMN name SET NOT NULL,
    ADD CONSTRAINT repositories_owner_actor_id_fkey
        FOREIGN KEY (owner_actor_id) REFERENCES actors (id),
    ADD CONSTRAINT repositories_name_format CHECK (
        octet_length(name) BETWEEN 1 AND 100
        AND name ~ '^[a-z0-9]([a-z0-9._-]*[a-z0-9])?$'
    ),
    ADD CONSTRAINT repositories_owner_name_key UNIQUE (owner_actor_id, name);

ALTER TABLE repository_creation_requests
    ADD COLUMN repository_name TEXT;

UPDATE repository_creation_requests AS request
SET repository_name = repository.name
FROM repositories AS repository
WHERE repository.id = request.repository_id;

ALTER TABLE repository_creation_requests
    ALTER COLUMN repository_name SET NOT NULL,
    ADD CONSTRAINT repository_creation_requests_name_format CHECK (
        octet_length(repository_name) BETWEEN 1 AND 100
        AND repository_name ~ '^[a-z0-9]([a-z0-9._-]*[a-z0-9])?$'
    );
