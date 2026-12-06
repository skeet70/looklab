CREATE TABLE unmapped_contributions (
    contribution_id TEXT NOT NULL PRIMARY KEY REFERENCES contributions (id),
    serial_hmac BLOB CHECK (serial_hmac IS NULL OR length(serial_hmac) = 32),
    checked_snapshot_version INTEGER NOT NULL DEFAULT 0
);

CREATE TRIGGER discard_withdrawn_unmapped_settings
AFTER DELETE ON unmapped_contributions
WHEN (SELECT status FROM contributions WHERE id = OLD.contribution_id) = 'withdrawn'
BEGIN
    UPDATE contribution_images SET meta = json_remove(meta, '$.look')
    WHERE contribution_id = OLD.contribution_id;
END;
