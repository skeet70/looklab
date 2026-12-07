ALTER TABLE model_calibration_versions ADD COLUMN body_evidence TEXT NOT NULL DEFAULT '{}' CHECK (json_valid(body_evidence));
