-- A namespace owns repository paths. Its service actor has no Hydra login.
CREATE TABLE organization_namespaces (
    organization_id UUID PRIMARY KEY,
    owner_actor_id UUID NOT NULL UNIQUE REFERENCES actors(id)
);
