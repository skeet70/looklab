CREATE TABLE credential_evidence_exclusions (
    credential_id TEXT NOT NULL PRIMARY KEY REFERENCES credentials (id),
    excluded_at   INTEGER NOT NULL
);
