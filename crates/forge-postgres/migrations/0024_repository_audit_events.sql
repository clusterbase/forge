CREATE TABLE repository_audit_events (
    sequence BIGSERIAL PRIMARY KEY,
    repository_id UUID NOT NULL REFERENCES repositories (id),
    actor_id UUID NOT NULL REFERENCES actors (id),
    operation TEXT NOT NULL CHECK (
        operation ~ '^[a-z]+(\.[a-z]+)*$' AND octet_length(operation) <= 64
    ),
    outcome TEXT NOT NULL CHECK (outcome IN ('accepted', 'rejected')),
    target TEXT NOT NULL CHECK (
        target <> '' AND octet_length(target) <= 1024
    ),
    reason TEXT CHECK (
        reason IS NULL OR (reason <> '' AND octet_length(reason) <= 128)
    ),
    idempotency_key UUID,
    created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    CONSTRAINT repository_audit_events_outcome_reason CHECK (
        (outcome = 'accepted' AND reason IS NULL)
        OR (outcome = 'rejected' AND reason IS NOT NULL)
    )
);

CREATE INDEX repository_audit_events_repository_sequence_idx
    ON repository_audit_events (repository_id, sequence DESC);

CREATE FUNCTION reject_repository_audit_event_change()
RETURNS TRIGGER
LANGUAGE plpgsql
AS $$
BEGIN
    RAISE EXCEPTION 'repository audit events are append-only';
END;
$$;

CREATE TRIGGER repository_audit_events_append_only
BEFORE UPDATE OR DELETE ON repository_audit_events
FOR EACH ROW EXECUTE FUNCTION reject_repository_audit_event_change();
