ALTER TABLE repositories
    ADD COLUMN default_ref_name TEXT NOT NULL DEFAULT 'refs/heads/main',
    ADD CONSTRAINT repositories_default_ref_name_shape CHECK (
        default_ref_name LIKE 'refs/heads/%'
        AND octet_length(default_ref_name) <= 1024
    );
