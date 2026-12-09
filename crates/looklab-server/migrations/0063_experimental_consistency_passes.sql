-- Private experimental scoring provenance. Reuse requires the same pure input
-- and the full diagnostic output currently held by the subject.
CREATE TABLE model_experimental_consistency_passes (
    id INTEGER PRIMARY KEY,
    subject_key TEXT NOT NULL REFERENCES model_subjects(key),
    input_digest TEXT NOT NULL,
    prior_digest TEXT NOT NULL,
    output_digest TEXT NOT NULL,
    recorded_at INTEGER NOT NULL
);

CREATE INDEX model_experimental_consistency_passes_lookup
    ON model_experimental_consistency_passes(subject_key, input_digest, output_digest, id DESC);

CREATE TABLE model_experimental_consistency_jobs (
    job_id TEXT NOT NULL REFERENCES jobs(id),
    attempts INTEGER NOT NULL CHECK (attempts > 0),
    pass_id INTEGER NOT NULL REFERENCES model_experimental_consistency_passes(id),
    scored_images INTEGER NOT NULL CHECK (scored_images >= 0),
    PRIMARY KEY (job_id, attempts)
);

-- A mutable reservation is separate from the immutable scoring history.
CREATE TABLE model_experimental_consistency_work (
    subject_key TEXT NOT NULL PRIMARY KEY REFERENCES model_subjects(key),
    job_id TEXT NOT NULL REFERENCES jobs(id),
    attempts INTEGER NOT NULL CHECK (attempts > 0)
);

CREATE TRIGGER model_experimental_consistency_passes_no_update
BEFORE UPDATE ON model_experimental_consistency_passes
BEGIN
    SELECT RAISE(ABORT, 'experimental consistency passes are append-only');
END;

CREATE TRIGGER model_experimental_consistency_passes_no_delete
BEFORE DELETE ON model_experimental_consistency_passes
BEGIN
    SELECT RAISE(ABORT, 'experimental consistency passes are append-only');
END;

CREATE TRIGGER model_experimental_consistency_jobs_no_update
BEFORE UPDATE ON model_experimental_consistency_jobs
BEGIN
    SELECT RAISE(ABORT, 'experimental consistency job attachments are append-only');
END;

CREATE TRIGGER model_experimental_consistency_jobs_no_delete
BEFORE DELETE ON model_experimental_consistency_jobs
BEGIN
    SELECT RAISE(ABORT, 'experimental consistency job attachments are append-only');
END;
