ALTER TABLE changes ADD COLUMN head_ref_name TEXT;

UPDATE changes AS change
SET head_ref_name = revision.head_ref_name
FROM change_revisions AS revision
WHERE revision.change_id = change.id AND revision.number = 1;

ALTER TABLE changes ALTER COLUMN head_ref_name SET NOT NULL;
ALTER TABLE changes ADD CHECK (
    head_ref_name LIKE 'refs/heads/%' AND octet_length(head_ref_name) <= 1024
);

CREATE INDEX changes_open_head_ref_idx
    ON changes (repository_id, head_ref_name) WHERE state = 'open';

ALTER TABLE change_revisions DROP CONSTRAINT change_revisions_check1;
