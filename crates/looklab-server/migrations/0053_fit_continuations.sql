-- SPDX-License-Identifier: AGPL-3.0-or-later

ALTER TABLE jobs ADD COLUMN continuation INTEGER NOT NULL DEFAULT 0 CHECK (continuation IN (0, 1));

CREATE TABLE model_numerical_blockers (
    kind TEXT NOT NULL CHECK (kind IN ('calibration', 'family')),
    scope TEXT NOT NULL,
    subject_key TEXT NOT NULL REFERENCES model_subjects(key),
    input_digest TEXT NOT NULL,
    blocked_at INTEGER NOT NULL,
    PRIMARY KEY (kind, scope, subject_key)
);

CREATE INDEX model_numerical_blocker_subject ON model_numerical_blockers(subject_key);
