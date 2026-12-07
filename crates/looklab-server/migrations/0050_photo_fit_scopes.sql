CREATE TABLE model_photo_fit_scopes (
    contribution_id TEXT PRIMARY KEY NOT NULL REFERENCES contributions (id) ON DELETE CASCADE,
    realization_key TEXT REFERENCES model_subjects (key),
    native_family TEXT
);

CREATE TABLE model_realization_work_phases (
    subject_key TEXT PRIMARY KEY NOT NULL REFERENCES model_pending_work (subject_key),
    native_generation INTEGER NOT NULL CHECK (native_generation >= 0),
    recipe_generation INTEGER NOT NULL CHECK (recipe_generation > native_generation)
);
