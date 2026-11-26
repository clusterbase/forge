CREATE INDEX repository_refs_branch_name_c_idx
    ON repository_refs (repository_id, name COLLATE "C")
    INCLUDE (object_id, generation)
    WHERE name LIKE 'refs/heads/%';
