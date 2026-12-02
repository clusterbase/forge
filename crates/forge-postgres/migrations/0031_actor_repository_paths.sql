-- Current handles and the original machine-assigned publish path share one unique namespace.
CREATE TABLE actor_repository_paths (
    handle TEXT PRIMARY KEY,
    id UUID NOT NULL REFERENCES actors(id) ON DELETE CASCADE
);
CREATE INDEX actor_repository_paths_actor ON actor_repository_paths(id);
INSERT INTO actor_repository_paths (handle, id) SELECT handle, id FROM actors;

CREATE FUNCTION register_actor_repository_path() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        IF OLD.handle = NEW.handle THEN
            RETURN NEW;
        END IF;
        IF OLD.handle <> 'user-' || replace(OLD.id::text, '-', '') THEN
            DELETE FROM actor_repository_paths WHERE handle = OLD.handle AND id = OLD.id;
        END IF;
    END IF;
    -- An actor may reclaim its own generated path. A path held by another actor
    -- produces the same uniqueness violation as claiming an occupied handle.
    IF NOT EXISTS (SELECT 1 FROM actor_repository_paths WHERE handle = NEW.handle AND id = NEW.id) THEN
        INSERT INTO actor_repository_paths (handle, id) VALUES (NEW.handle, NEW.id);
    END IF;
    RETURN NEW;
END
$$;
CREATE TRIGGER actors_repository_path AFTER INSERT OR UPDATE OF handle ON actors
FOR EACH ROW EXECUTE FUNCTION register_actor_repository_path();
