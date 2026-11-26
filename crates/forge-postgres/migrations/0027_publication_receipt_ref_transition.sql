ALTER TABLE publication_receipt_refs
    ADD CONSTRAINT publication_receipt_refs_object_transition
    CHECK (previous_object_id IS NOT NULL OR new_object_id IS NOT NULL);
