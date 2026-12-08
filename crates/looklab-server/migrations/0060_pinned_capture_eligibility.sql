CREATE TABLE model_pinned_fit_outcomes (
    subject_key TEXT NOT NULL,
    target TEXT NOT NULL CHECK (json_valid(target)),
    fit_digest TEXT NOT NULL,
    scope TEXT NOT NULL CHECK (scope IN ('realization', 'recipe', 'experimental_calibration')),
    waiting_reason TEXT CHECK (waiting_reason IS NULL OR json_valid(waiting_reason)),
    completed INTEGER NOT NULL CHECK (completed IN (0, 1)),
    published_revision TEXT REFERENCES model_realization_revisions(id) ON DELETE SET NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (subject_key, scope, fit_digest)
);

CREATE TABLE model_pinned_fit_captures (
    subject_key TEXT NOT NULL,
    fit_digest TEXT NOT NULL,
    scope TEXT NOT NULL,
    contribution_id TEXT NOT NULL REFERENCES contributions(id) ON DELETE CASCADE,
    image_id TEXT NOT NULL REFERENCES contribution_images(id) ON DELETE CASCADE,
    eligibility TEXT NOT NULL CHECK (json_valid(eligibility)),
    PRIMARY KEY (subject_key, scope, fit_digest, image_id),
    FOREIGN KEY (subject_key, scope, fit_digest)
        REFERENCES model_pinned_fit_outcomes(subject_key, scope, fit_digest) ON DELETE CASCADE
);

CREATE INDEX model_pinned_fit_captures_by_contribution
    ON model_pinned_fit_captures(contribution_id);
