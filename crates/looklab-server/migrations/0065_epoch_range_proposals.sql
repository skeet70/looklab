-- The server files `epoch_range` proposals for firmware outside every declared range
-- (docs/03, epoch map) with the `system` origin. SQLite cannot widen a CHECK in place, so the
-- table is rebuilt inside the migration's transaction. Foreign keys are deferred to the commit:
-- dropping the old table orphans the child rows, and re-inserting every proposal into the new
-- table under the same name resolves each of them. Every row is copied unchanged.

PRAGMA defer_foreign_keys = ON;

CREATE TEMP TABLE proposals_0064 AS SELECT
    id, credential_id, origin, type, payload, human_summary, evidence, status, created_at,
    round_trip_report, publication, published_version, published_hash, corrected_payload
FROM proposals;

DROP TABLE proposals;

CREATE TABLE proposals (
    id                TEXT NOT NULL PRIMARY KEY,
    credential_id     TEXT REFERENCES credentials (id),
    origin            TEXT NOT NULL DEFAULT 'credential'
                             CHECK (origin IN ('credential', 'worker', 'system')),
    type              TEXT NOT NULL
                            CHECK (type IN ('body', 'schema_change', 'mapping', 'interface_profile',
                                            'lut_look', 'epoch_split', 'epoch_range', 'look_split',
                                            'gate_override')),
    payload           TEXT NOT NULL,
    human_summary     TEXT NOT NULL,
    evidence          TEXT NOT NULL DEFAULT '[]',
    status            TEXT NOT NULL,
    created_at        INTEGER NOT NULL,
    round_trip_report TEXT,
    publication       TEXT CHECK (publication IN ('pending', 'published')),
    published_version INTEGER,
    published_hash    TEXT,
    corrected_payload TEXT
);

INSERT INTO proposals
    (id, credential_id, origin, type, payload, human_summary, evidence, status, created_at,
     round_trip_report, publication, published_version, published_hash, corrected_payload)
SELECT
    id, credential_id, origin, type, payload, human_summary, evidence, status, created_at,
    round_trip_report, publication, published_version, published_hash, corrected_payload
FROM temp.proposals_0064;

DROP TABLE temp.proposals_0064;

CREATE INDEX proposals_by_credential ON proposals (credential_id, created_at);
CREATE INDEX proposals_by_status ON proposals (status, created_at);
