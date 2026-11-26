ALTER TABLE change_landings ADD COLUMN commit_id BYTEA;
UPDATE change_landings AS landing SET commit_id = revision.head_commit_id
FROM change_revisions AS revision
WHERE revision.change_id = landing.change_id AND revision.number = landing.revision_number;
ALTER TABLE change_landings ALTER COLUMN commit_id SET NOT NULL;
ALTER TABLE change_landings ADD CHECK (octet_length(commit_id) = 20);
