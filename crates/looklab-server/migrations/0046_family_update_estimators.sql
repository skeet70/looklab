DROP VIEW model_effective_bundles;
DROP VIEW model_effective_projections;
DROP VIEW model_superseded_realization_estimators;

CREATE TEMP TABLE saved_bundle_realizations AS SELECT * FROM model_bundle_revision_realizations;
DROP TABLE model_bundle_revision_realizations;

CREATE TABLE model_realization_revisions_new (
    id                          TEXT NOT NULL PRIMARY KEY,
    subject_key                 TEXT NOT NULL REFERENCES model_subjects (key),
    body                        TEXT NOT NULL,
    version                     INTEGER NOT NULL CHECK (version > 0),
    family                      TEXT NOT NULL,
    target_version              INTEGER NOT NULL CHECK (target_version > 0),
    body_state_version          INTEGER NOT NULL CHECK (body_state_version > 0),
    input_transform_version     INTEGER NOT NULL,
    realization_params_version  INTEGER NOT NULL,
    control_response_version    INTEGER NOT NULL,
    clip_k                      REAL NOT NULL,
    status                      TEXT NOT NULL CHECK (status IN ('candidate', 'diagnostic')),
    status_reason               TEXT,
    numerical                   TEXT NOT NULL CHECK (numerical IN ('passed', 'failed')),
    release_gates               TEXT NOT NULL CHECK (release_gates IN ('passed', 'failed')),
    created_at                  INTEGER NOT NULL,
    estimator                   TEXT NOT NULL DEFAULT 'conditional'
                                CHECK (estimator IN ('family_update', 'conditional', 'diagnostic', 'component_joint')),
    UNIQUE (subject_key, version),
    FOREIGN KEY (family, target_version) REFERENCES look_versions (look, version),
    FOREIGN KEY (body, body_state_version) REFERENCES model_body_states (body, version)
);
INSERT INTO model_realization_revisions_new SELECT * FROM model_realization_revisions;
DROP TABLE model_realization_revisions;
ALTER TABLE model_realization_revisions_new RENAME TO model_realization_revisions;
CREATE INDEX model_realization_revisions_by_target ON model_realization_revisions (family, target_version);
CREATE INDEX model_realization_revisions_by_estimator
    ON model_realization_revisions (subject_key, family, target_version, estimator);
CREATE INDEX model_subjects_realization_scope ON model_subjects (body, epoch, native_sim)
    WHERE kind = 'body_realization';
CREATE TRIGGER model_realization_revisions_no_replace BEFORE INSERT ON model_realization_revisions
WHEN EXISTS (
    SELECT 1 FROM model_realization_revisions
    WHERE id = NEW.id OR (subject_key = NEW.subject_key AND version = NEW.version))
BEGIN SELECT RAISE(ABORT, 'model_realization_revisions is append-only'); END;
CREATE TRIGGER model_realization_revisions_no_update BEFORE UPDATE ON model_realization_revisions
BEGIN SELECT RAISE(ABORT, 'model_realization_revisions is append-only'); END;
CREATE TRIGGER model_realization_revisions_no_delete BEFORE DELETE ON model_realization_revisions
BEGIN SELECT RAISE(ABORT, 'model_realization_revisions is append-only'); END;

CREATE TABLE model_bundle_revision_realizations (
    bundle_id      TEXT NOT NULL REFERENCES model_bundle_revisions (id),
    realization_id TEXT NOT NULL REFERENCES model_realization_revisions (id),
    PRIMARY KEY (bundle_id, realization_id)
);
INSERT INTO model_bundle_revision_realizations SELECT * FROM saved_bundle_realizations;
DROP TABLE saved_bundle_realizations;
CREATE INDEX model_bundle_realizations_by_realization ON model_bundle_revision_realizations (realization_id);
CREATE TRIGGER model_bundle_revision_realizations_no_update BEFORE UPDATE ON model_bundle_revision_realizations
BEGIN SELECT RAISE(ABORT, 'model_bundle_revision_realizations is append-only'); END;
CREATE TRIGGER model_bundle_revision_realizations_no_delete BEFORE DELETE ON model_bundle_revision_realizations
BEGIN SELECT RAISE(ABORT, 'model_bundle_revision_realizations is append-only'); END;

CREATE TRIGGER model_family_calibration_bind_before_fit BEFORE INSERT ON model_family_calibration_pins
WHEN EXISTS (SELECT 1 FROM model_realization_revisions r
    WHERE r.family = NEW.family AND r.target_version = NEW.target_version)
OR EXISTS (SELECT 1 FROM model_subject_revisions r
    WHERE r.subject_key = 'shared_family:' || NEW.family AND r.revision = NEW.target_version AND r.role = 'target')
OR EXISTS (SELECT 1 FROM lut_imports l WHERE l.look = NEW.family AND l.version = NEW.target_version)
BEGIN SELECT RAISE(ABORT, 'calibration binds only a new native family target'); END;

CREATE TRIGGER model_family_calibration_covers_family BEFORE INSERT ON model_family_calibration_pins
WHEN NOT EXISTS (SELECT 1 FROM model_calibration_members m
    WHERE m.calibration_id = NEW.calibration_id AND m.family = NEW.family)
BEGIN SELECT RAISE(ABORT, 'calibration does not cover the family'); END;

CREATE VIEW model_family_calibration_members AS
SELECT p.family, p.target_version, p.calibration_id, s.key AS subject_key,
       m.body, b.body_state_version, b.input_transform_version
FROM model_family_calibration_pins p
JOIN model_calibration_members m ON m.calibration_id = p.calibration_id AND m.family = p.family
JOIN model_calibration_body_states b ON b.calibration_id = p.calibration_id AND b.body = m.body
JOIN model_subjects s ON s.body = m.body AND s.epoch = m.epoch AND s.native_sim = m.native_sim
WHERE s.kind = 'body_realization';

CREATE TRIGGER model_realization_estimator_pin BEFORE INSERT ON model_realization_revisions
BEGIN
    SELECT RAISE(ABORT, 'component_joint is a historical estimator')
    WHERE NEW.estimator = 'component_joint';

    SELECT RAISE(ABORT, 'family_update requires the exact member calibration')
    WHERE NEW.estimator = 'family_update' AND (NEW.status <> 'candidate' OR NOT EXISTS (
        SELECT 1 FROM model_family_calibration_members m
        WHERE m.family = NEW.family AND m.target_version = NEW.target_version AND m.subject_key = NEW.subject_key
          AND m.body = NEW.body AND m.body_state_version = NEW.body_state_version
          AND m.input_transform_version = NEW.input_transform_version));

    SELECT RAISE(ABORT, 'realization differs from the pinned body calibration')
    WHERE EXISTS (
        SELECT 1 FROM model_family_calibration_pins p
        JOIN model_calibration_body_states b ON b.calibration_id = p.calibration_id AND b.body = NEW.body
        WHERE p.family = NEW.family AND p.target_version = NEW.target_version
          AND (b.body_state_version <> NEW.body_state_version OR b.input_transform_version <> NEW.input_transform_version));

    SELECT RAISE(ABORT, 'an uncovered body requires an experimental calibration')
    WHERE EXISTS (
        SELECT 1 FROM model_family_calibration_pins p
        WHERE p.family = NEW.family AND p.target_version = NEW.target_version
          AND NOT EXISTS (SELECT 1 FROM model_calibration_body_states b
              WHERE b.calibration_id = p.calibration_id AND b.body = NEW.body))
      AND NOT EXISTS (
        SELECT 1 FROM model_calibration_body_states b
        JOIN model_calibration_versions c ON c.id = b.calibration_id
        WHERE b.body = NEW.body AND b.body_state_version = NEW.body_state_version
          AND b.input_transform_version = NEW.input_transform_version AND c.lane = 'experimental');
END;

CREATE VIEW model_superseded_realization_estimators AS
SELECT conditional.id
FROM model_realization_revisions conditional
WHERE conditional.estimator = 'conditional' AND (
    EXISTS (
        SELECT 1 FROM model_family_calibration_members m
        WHERE m.subject_key = conditional.subject_key AND m.family = conditional.family
          AND m.target_version = conditional.target_version)
    OR (
        NOT EXISTS (
            SELECT 1 FROM model_family_calibration_pins p
            WHERE p.family = conditional.family AND p.target_version = conditional.target_version)
        AND EXISTS (
            SELECT 1 FROM model_realization_revisions joint
            WHERE joint.subject_key = conditional.subject_key AND joint.family = conditional.family
              AND joint.target_version = conditional.target_version AND joint.estimator = 'component_joint')));

CREATE VIEW model_effective_projections AS
SELECT p.subject_key, p."use", p.capability, p.scope_key, p.selected_report_id,
       p.selected_candidate_kind, p.selected_candidate_id, p.selected_candidate_target,
       p.selected_candidate_version, p.pending_generation, p.updated_at,
       CASE WHEN superseded.id IS NULL THEN p.applicability ELSE 'invalidated' END AS applicability,
       CASE WHEN superseded.id IS NULL THEN p.invalidated_reason ELSE 'superseded' END AS invalidated_reason
FROM model_current_projections p
LEFT JOIN model_superseded_realization_estimators superseded
    ON superseded.id = p.selected_candidate_id AND p.applicability = 'current';

CREATE VIEW model_effective_bundles AS
WITH projections AS (
    SELECT p.*, p.applicability = 'current' AND EXISTS (
        SELECT 1 FROM model_bundle_revision_realizations binding
        JOIN model_superseded_realization_estimators superseded ON superseded.id = binding.realization_id
        WHERE binding.bundle_id = p.bundle_id
    ) AS estimator_superseded
    FROM model_bundle_current p
)
SELECT body, epoch, "use", bundle_id,
       CASE WHEN estimator_superseded THEN 'invalidated' ELSE applicability END AS applicability,
       CASE WHEN estimator_superseded THEN 'superseded' ELSE invalidated_reason END AS invalidated_reason
FROM projections;
