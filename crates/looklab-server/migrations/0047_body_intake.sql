CREATE UNIQUE INDEX body_registration_once ON audit_log (json_extract(payload, '$.body'))
    WHERE type = 'body_auto_registered';

CREATE TABLE body_first_uploads (
    body TEXT NOT NULL PRIMARY KEY,
    contribution_id TEXT NOT NULL UNIQUE REFERENCES contributions (id)
);

ALTER TABLE contributions ADD COLUMN schema_snapshot_version INTEGER
    CHECK (schema_snapshot_version IS NULL OR schema_snapshot_version > 0);
