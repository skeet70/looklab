CREATE TABLE model_calibration_pending (
    body TEXT NOT NULL,
    lane TEXT NOT NULL CHECK (lane IN ('qualified', 'seed', 'experimental')),
    generation INTEGER NOT NULL CHECK (generation > 0),
    consumed_generation INTEGER NOT NULL DEFAULT 0 CHECK (consumed_generation BETWEEN 0 AND generation),
    dispatched_generation INTEGER NOT NULL DEFAULT 0 CHECK (dispatched_generation BETWEEN 0 AND generation),
    PRIMARY KEY (body, lane)
);

CREATE TABLE model_calibration_schedule (
    scope TEXT PRIMARY KEY NOT NULL,
    input_digest TEXT,
    next_due INTEGER NOT NULL,
    active INTEGER NOT NULL DEFAULT 1 CHECK (active IN (0, 1)),
    waiting_reason TEXT CHECK (waiting_reason IN ('input_transform', 'native_evidence', 'qualified_scoring', 'uncertified')),
    checkpoint BLOB,
    ready_calibration_id TEXT REFERENCES model_calibration_versions (id)
);

CREATE TABLE model_calibration_repairs (
    calibration_id TEXT PRIMARY KEY NOT NULL REFERENCES model_calibration_versions (id),
    first_removed_at INTEGER NOT NULL,
    last_removed_at INTEGER NOT NULL
);

CREATE TABLE model_fit_dispatched (
    subject_key TEXT PRIMARY KEY NOT NULL REFERENCES model_subjects (key),
    generation INTEGER NOT NULL CHECK (generation > 0)
);

CREATE TABLE model_family_native_endpoints (
    family TEXT NOT NULL,
    previous_support TEXT NOT NULL CHECK (json_valid(previous_support)),
    target_version INTEGER NOT NULL,
    calibration_id TEXT NOT NULL REFERENCES model_calibration_versions (id),
    native_fingerprint TEXT NOT NULL,
    endpoint BLOB,
    PRIMARY KEY (family, target_version),
    FOREIGN KEY (family, target_version) REFERENCES model_family_calibration_pins (family, target_version)
);

CREATE INDEX model_fit_jobs_by_payload ON jobs (kind, payload)
    WHERE kind IN ('calibration_release', 'family_update', 'realization_fit');

DROP TABLE model_component_native_stage_families;
DROP TABLE model_component_native_stages;
