-- One identity provider per installation. A subject belongs to this issuer only.
CREATE TABLE forge_identity_issuer (
    singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    issuer TEXT NOT NULL CHECK (issuer <> '')
);
