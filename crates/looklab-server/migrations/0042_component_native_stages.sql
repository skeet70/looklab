CREATE TABLE model_component_native_stages (
    key TEXT PRIMARY KEY NOT NULL CHECK (length(key) = 64),
    state BLOB NOT NULL,
    recorded_at INTEGER NOT NULL
);

CREATE TABLE model_component_native_stage_families (
    family TEXT PRIMARY KEY NOT NULL,
    key TEXT NOT NULL REFERENCES model_component_native_stages (key) ON DELETE CASCADE
);

CREATE INDEX model_component_native_stage_families_by_key
    ON model_component_native_stage_families (key);
