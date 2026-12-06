CREATE TABLE model_calibration_versions (
    id                   TEXT PRIMARY KEY NOT NULL CHECK (length(id) = 64 AND id NOT GLOB '*[^0-9a-f]*'),
    lane                 TEXT NOT NULL CHECK (lane IN ('qualified', 'seed', 'experimental')),
    component_digest     TEXT NOT NULL,
    input_digest         TEXT NOT NULL,
    payload_sha256       TEXT NOT NULL,
    fitter               TEXT NOT NULL,
    evaluator            TEXT NOT NULL,
    model                TEXT NOT NULL,
    effective_options    TEXT NOT NULL,
    stationarity_nats    REAL NOT NULL CHECK (stationarity_nats BETWEEN 0 AND 0.001),
    evidence_membership  TEXT NOT NULL CHECK (json_valid(evidence_membership)),
    gauge_designation    INTEGER REFERENCES audit_log (seq),
    created_at           INTEGER NOT NULL,
    UNIQUE (id, lane)
);

CREATE TABLE model_calibration_body_states (
    calibration_id     TEXT NOT NULL REFERENCES model_calibration_versions (id) DEFERRABLE INITIALLY DEFERRED,
    body               TEXT NOT NULL,
    input_transform_version INTEGER NOT NULL CHECK (input_transform_version BETWEEN 1 AND 4294967295),
    body_state_version INTEGER NOT NULL,
    PRIMARY KEY (calibration_id, body),
    UNIQUE (body, body_state_version),
    FOREIGN KEY (body, body_state_version) REFERENCES model_body_states (body, version)
);

CREATE TABLE model_calibration_members (
    calibration_id TEXT NOT NULL,
    family         TEXT NOT NULL,
    body           TEXT NOT NULL,
    epoch          INTEGER NOT NULL CHECK (epoch BETWEEN 0 AND 4294967295),
    native_sim     TEXT NOT NULL,
    PRIMARY KEY (calibration_id, family, body, epoch, native_sim),
    FOREIGN KEY (calibration_id, body) REFERENCES model_calibration_body_states (calibration_id, body)
);
CREATE INDEX model_calibration_members_by_body
    ON model_calibration_members (calibration_id, body);
CREATE INDEX model_calibration_members_by_family
    ON model_calibration_members (family, calibration_id, body);

CREATE TABLE model_calibration_current (
    body           TEXT NOT NULL,
    lane           TEXT NOT NULL,
    calibration_id TEXT NOT NULL,
    PRIMARY KEY (body, lane),
    FOREIGN KEY (calibration_id, body) REFERENCES model_calibration_body_states (calibration_id, body),
    FOREIGN KEY (calibration_id, lane) REFERENCES model_calibration_versions (id, lane)
);
CREATE INDEX model_calibration_current_by_version ON model_calibration_current (calibration_id);

CREATE VIEW model_family_calibration_current AS
SELECT DISTINCT m.family, c.lane, c.calibration_id
FROM model_calibration_current c
JOIN model_calibration_members m ON m.calibration_id = c.calibration_id AND m.body = c.body;

CREATE TABLE model_family_calibration_pins (
    family         TEXT NOT NULL,
    target_version INTEGER NOT NULL,
    calibration_id TEXT NOT NULL REFERENCES model_calibration_versions (id),
    PRIMARY KEY (family, target_version),
    FOREIGN KEY (family, target_version) REFERENCES look_versions (look, version)
);
CREATE INDEX model_family_calibration_pins_by_version ON model_family_calibration_pins (calibration_id);

CREATE TRIGGER model_calibration_versions_no_replace BEFORE INSERT ON model_calibration_versions
WHEN EXISTS (SELECT 1 FROM model_calibration_versions WHERE id = NEW.id)
BEGIN SELECT RAISE(ABORT, 'model_calibration_versions is append-only'); END;
CREATE TRIGGER model_calibration_body_states_sealed BEFORE INSERT ON model_calibration_body_states
WHEN EXISTS (SELECT 1 FROM model_calibration_versions WHERE id = NEW.calibration_id)
BEGIN SELECT RAISE(ABORT, 'calibration body states are sealed'); END;
CREATE TRIGGER model_calibration_members_sealed BEFORE INSERT ON model_calibration_members
WHEN EXISTS (SELECT 1 FROM model_calibration_versions WHERE id = NEW.calibration_id)
BEGIN SELECT RAISE(ABORT, 'calibration members are sealed'); END;
CREATE TRIGGER model_family_calibration_pins_no_replace BEFORE INSERT ON model_family_calibration_pins
WHEN EXISTS (
    SELECT 1 FROM model_family_calibration_pins WHERE family = NEW.family AND target_version = NEW.target_version)
BEGIN SELECT RAISE(ABORT, 'model_family_calibration_pins is append-only'); END;
CREATE TRIGGER model_calibration_versions_no_update BEFORE UPDATE ON model_calibration_versions
BEGIN SELECT RAISE(ABORT, 'model_calibration_versions is append-only'); END;
CREATE TRIGGER model_calibration_versions_no_delete BEFORE DELETE ON model_calibration_versions
BEGIN SELECT RAISE(ABORT, 'model_calibration_versions is append-only'); END;
CREATE TRIGGER model_calibration_body_states_no_update BEFORE UPDATE ON model_calibration_body_states
BEGIN SELECT RAISE(ABORT, 'model_calibration_body_states is append-only'); END;
CREATE TRIGGER model_calibration_body_states_no_delete BEFORE DELETE ON model_calibration_body_states
BEGIN SELECT RAISE(ABORT, 'model_calibration_body_states is append-only'); END;
CREATE TRIGGER model_calibration_members_no_update BEFORE UPDATE ON model_calibration_members
BEGIN SELECT RAISE(ABORT, 'model_calibration_members is append-only'); END;
CREATE TRIGGER model_calibration_members_no_delete BEFORE DELETE ON model_calibration_members
BEGIN SELECT RAISE(ABORT, 'model_calibration_members is append-only'); END;
CREATE TRIGGER model_family_calibration_pins_no_update BEFORE UPDATE ON model_family_calibration_pins
BEGIN SELECT RAISE(ABORT, 'model_family_calibration_pins is append-only'); END;
CREATE TRIGGER model_family_calibration_pins_no_delete BEFORE DELETE ON model_family_calibration_pins
BEGIN SELECT RAISE(ABORT, 'model_family_calibration_pins is append-only'); END;

CREATE TABLE model_dependencies_new (
    owner_kind TEXT NOT NULL
               CHECK (owner_kind IN ('report', 'realization_revision', 'family_head',
                                     'target_eligibility', 'bundle_revision', 'body_state',
                                     'calibration_version')),
    owner_id   TEXT NOT NULL,
    kind       TEXT NOT NULL
               CHECK (kind IN ('contribution', 'image', 'root_admission', 'transform',
                               'profile', 'schema', 'family_version', 'realization_revision',
                               'rule_version', 'identity_resolution', 'standing', 'cohort',
                               'gauge', 'model_source', 'effective_options', 'probe_set',
                               'partition_policy', 'engine_qualification', 'published_target',
                               'report', 'bundle_revision', 'body_state', 'root_weighting',
                               'calibration_version', 'credential', 'capture_group',
                               'gauge_designation')),
    target     TEXT NOT NULL,
    required   INTEGER NOT NULL CHECK (required IN (0, 1)),
    generation INTEGER NOT NULL CHECK (generation >= 0),
    PRIMARY KEY (owner_kind, owner_id, kind, target)
);
INSERT INTO model_dependencies_new SELECT * FROM model_dependencies;
DROP TABLE model_dependencies;
ALTER TABLE model_dependencies_new RENAME TO model_dependencies;
CREATE INDEX model_dependencies_by_target ON model_dependencies (kind, target, required);
CREATE TRIGGER model_dependencies_no_update BEFORE UPDATE ON model_dependencies
BEGIN SELECT RAISE(ABORT, 'model_dependencies is append-only'); END;
CREATE TRIGGER model_dependencies_no_delete BEFORE DELETE ON model_dependencies
BEGIN SELECT RAISE(ABORT, 'model_dependencies is append-only'); END;
CREATE TRIGGER model_calibration_dependencies_sealed BEFORE INSERT ON model_dependencies
WHEN NEW.owner_kind = 'calibration_version' AND EXISTS (
    SELECT 1 FROM model_calibration_versions WHERE id = NEW.owner_id)
BEGIN SELECT RAISE(ABORT, 'calibration dependencies are sealed'); END;

DROP VIEW blob_references;
CREATE VIEW blob_references AS
    SELECT lower(hex(hash)) AS hash FROM blobs
    UNION SELECT lower(hex(hash)) FROM blob_staging
    UNION SELECT lower(hex(sha256)) FROM fixture_uploads
    UNION SELECT lower(hex(sha256)) FROM lut_uploads
    UNION SELECT lower(json_extract(artifact.value, '$.sha256'))
      FROM version_manifests, json_each(version_manifests.artifacts) AS artifact
    UNION SELECT lower(artifact_sha256) FROM model_artifact_bindings
    UNION SELECT lower(profile_sha256) FROM model_body_states WHERE profile_sha256 IS NOT NULL
    UNION SELECT lower(input_transform_sha256) FROM model_body_states
    UNION SELECT lower(body_params_sha256) FROM model_body_states
    UNION SELECT lower(gauge_sha256) FROM model_body_states
    UNION SELECT lower(artifact_sha256) FROM model_subject_revisions WHERE artifact_sha256 IS NOT NULL
    UNION SELECT lower(native_warm_state_sha256) FROM model_subject_revisions WHERE native_warm_state_sha256 IS NOT NULL
    UNION SELECT lower(json_extract(artifact.value, '$.sha256'))
      FROM model_target_eligibility_snapshots,
           json_each(model_target_eligibility_snapshots.artifacts) AS artifact
    UNION SELECT lower(sha256) FROM published_input_transforms
    UNION SELECT lower(manifest_sha256) FROM published_interface_revisions
    UNION SELECT lower(definition_sha256) FROM published_interface_revisions
    UNION SELECT lower(report_sha256) FROM published_interface_revisions
    UNION SELECT payload_sha256 FROM model_calibration_versions;
