ALTER TABLE object_locations
    DROP CONSTRAINT object_locations_byte_length_check,
    ADD CONSTRAINT object_locations_byte_length_nonnegative
        CHECK (byte_length >= 0);
