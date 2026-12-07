CREATE TABLE model_firmware_reference_history (
    id INTEGER PRIMARY KEY,
    subject_key TEXT NOT NULL REFERENCES model_subjects(key),
    firmware_version TEXT NOT NULL,
    native_captures INTEGER NOT NULL CHECK (native_captures > 0),
    recorded_at INTEGER NOT NULL,
    reason TEXT NOT NULL CHECK (reason IN ('initial_fit', 'reference_lost'))
);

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
