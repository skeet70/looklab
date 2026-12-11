-- A firmware reference change records the reference it replaced and the evidence that released it,
-- and a moderator may re-anchor by the documented rule (docs/02 §4.2). The append-only history
-- table is rebuilt for the new reason and columns; every existing row is copied unchanged, and a
-- 'reference_lost' row's previous reference is the row before it for the same subject.

DROP TRIGGER model_firmware_reference_history_no_update;
DROP TRIGGER model_firmware_reference_history_no_delete;
ALTER TABLE model_firmware_reference_history RENAME TO model_firmware_reference_history_0055;

CREATE TABLE model_firmware_reference_history (
    id INTEGER PRIMARY KEY,
    subject_key TEXT NOT NULL REFERENCES model_subjects(key),
    firmware_version TEXT NOT NULL,
    native_captures INTEGER NOT NULL CHECK (native_captures > 0),
    recorded_at INTEGER NOT NULL,
    reason TEXT NOT NULL CHECK (reason IN ('initial_fit', 'reference_lost', 'moderator')),
    previous_version TEXT,
    evidence TEXT,
    CHECK (reason != 'initial_fit' OR previous_version IS NULL),
    CHECK (reason != 'moderator' OR (previous_version IS NOT NULL AND evidence IS NOT NULL))
);

INSERT INTO model_firmware_reference_history
    (id, subject_key, firmware_version, native_captures, recorded_at, reason, previous_version)
SELECT current.id, current.subject_key, current.firmware_version, current.native_captures,
       current.recorded_at, current.reason,
       CASE WHEN current.reason = 'reference_lost' THEN (
           SELECT earlier.firmware_version FROM model_firmware_reference_history_0055 AS earlier
           WHERE earlier.subject_key = current.subject_key AND earlier.id < current.id
           ORDER BY earlier.id DESC LIMIT 1
       ) END
FROM model_firmware_reference_history_0055 AS current;

DROP TABLE model_firmware_reference_history_0055;

CREATE INDEX model_firmware_reference_history_subject
    ON model_firmware_reference_history(subject_key, id DESC);

CREATE TRIGGER model_firmware_reference_history_no_update
BEFORE UPDATE ON model_firmware_reference_history
BEGIN
    SELECT RAISE(ABORT, 'model_firmware_reference_history is append-only');
END;

CREATE TRIGGER model_firmware_reference_history_no_delete
BEFORE DELETE ON model_firmware_reference_history
BEGIN
    SELECT RAISE(ABORT, 'model_firmware_reference_history is append-only');
END;
