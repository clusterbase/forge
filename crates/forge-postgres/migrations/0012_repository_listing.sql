CREATE INDEX repository_permissions_actor_repository_idx
    ON repository_permissions (actor_id, repository_id);
