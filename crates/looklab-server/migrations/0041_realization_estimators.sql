ALTER TABLE model_realization_revisions ADD COLUMN estimator TEXT NOT NULL DEFAULT 'conditional'
    CHECK (estimator IN ('component_joint', 'conditional', 'diagnostic'));

DROP TRIGGER model_realization_revisions_no_update;

UPDATE model_realization_revisions AS diagnostic SET estimator = 'diagnostic'
WHERE status = 'diagnostic' AND EXISTS (
    SELECT 1 FROM model_artifact_bindings artifact
    WHERE artifact.owner_kind = 'realization_revision' AND artifact.owner_id = diagnostic.id
        AND artifact.role = 'fit_diagnostic'
);

-- The family release and its first native/recipe pair shared the publication's now binding.
WITH joint_pairs AS (
    SELECT native.id AS native_id, recipe.id AS recipe_id
    FROM model_realization_revisions native
    JOIN model_subjects family ON family.family = native.family AND family.kind = 'shared_family'
    JOIN model_subject_revisions release ON release.subject_key = family.key
        AND release.revision = native.target_version AND release.role = 'target' AND release.recorded_at = native.created_at
    JOIN model_subject_revisions native_stage ON native_stage.subject_key = native.subject_key
        AND native_stage.revision = native.version AND native_stage.role = 'native'
    JOIN model_realization_revisions recipe ON recipe.subject_key = native.subject_key
        AND recipe.family = native.family AND recipe.target_version = native.target_version
        AND recipe.version = native.version + 1 AND recipe.created_at = native.created_at
    JOIN model_subject_revisions recipe_stage ON recipe_stage.subject_key = recipe.subject_key
        AND recipe_stage.revision = recipe.version AND recipe_stage.role = 'recipe'
    WHERE native.status = 'candidate' AND recipe.status = 'candidate'
      AND NOT EXISTS (
          SELECT 1 FROM model_realization_revisions earlier
          WHERE earlier.subject_key = native.subject_key AND earlier.family = native.family
            AND earlier.target_version = native.target_version AND earlier.status = 'candidate'
            AND earlier.version < native.version
      )
)
UPDATE model_realization_revisions SET estimator = 'component_joint'
WHERE id IN (SELECT native_id FROM joint_pairs UNION ALL SELECT recipe_id FROM joint_pairs);

CREATE TEMP TABLE estimator_backfill_guard (
    ok INTEGER NOT NULL CONSTRAINT ambiguous_legacy_realization_estimator CHECK (ok = 1)
);
INSERT INTO estimator_backfill_guard
SELECT NOT EXISTS (
    SELECT 1 FROM model_realization_revisions conditional
    WHERE conditional.estimator = 'conditional' AND NOT EXISTS (
        SELECT 1 FROM model_subjects family
        JOIN model_subject_revisions release ON release.subject_key = family.key
            AND release.revision = conditional.target_version AND release.role = 'target'
        WHERE family.family = conditional.family AND family.kind = 'shared_family'
          AND release.recorded_at < conditional.created_at
    )
);
DROP TABLE estimator_backfill_guard;

CREATE TRIGGER model_realization_revisions_no_update BEFORE UPDATE ON model_realization_revisions
BEGIN
    SELECT RAISE(ABORT, 'model_realization_revisions is append-only');
END;

CREATE INDEX model_realization_revisions_by_estimator
    ON model_realization_revisions (subject_key, family, target_version, estimator);

CREATE VIEW model_superseded_realization_estimators AS
SELECT conditional.id
FROM model_realization_revisions conditional
WHERE conditional.estimator = 'conditional' AND EXISTS (
    SELECT 1 FROM model_realization_revisions joint
    WHERE joint.subject_key = conditional.subject_key AND joint.family = conditional.family
        AND joint.target_version = conditional.target_version AND joint.estimator = 'component_joint'
);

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

UPDATE publication SET generation = generation + 1
WHERE EXISTS (SELECT 1 FROM model_superseded_realization_estimators);
