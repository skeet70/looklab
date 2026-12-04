-- The qualification event behind each subject's latest qualified rescoring (docs/05 §8.2).
CREATE TABLE model_rescoring_passes (
    subject_key     TEXT NOT NULL REFERENCES model_subjects (key),
    scope_key       TEXT NOT NULL CHECK (scope_key = 'all' OR length(scope_key) = 64),
    report_id       TEXT NOT NULL REFERENCES model_reports (id),
    inputs          TEXT NOT NULL CHECK (length(inputs) = 64),
    prior_report_id TEXT REFERENCES model_reports (id),
    recorded_at     INTEGER NOT NULL,
    PRIMARY KEY (subject_key, scope_key)
);
