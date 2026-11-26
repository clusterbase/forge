CREATE TABLE protected_refs (
    repository_id UUID NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    ref_name TEXT NOT NULL,
    required_approvals SMALLINT NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (repository_id, ref_name),
    CONSTRAINT protected_refs_ref_name_shape CHECK (
        ref_name LIKE 'refs/heads/%' AND octet_length(ref_name) <= 1024
    ),
    CONSTRAINT protected_refs_required_approvals CHECK (
        required_approvals BETWEEN 1 AND 100
    )
);
