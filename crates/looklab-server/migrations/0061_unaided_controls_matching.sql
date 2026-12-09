-- Historical reports and pinned bundle revisions are immutable. Only their
-- eligibility to back current recommendations changes with the protocol.

-- Bundle assembly omits an experimental head when it would be identical to
-- the qualified one. Before retiring the old qualification, retain that
-- already served, still eligible model as an explicitly experimental head.
-- The normal bundle-head trigger installs the same immutable per-sim pins
-- without a qualification report. Do not replace an existing experimental head.
INSERT INTO model_bundle_current (body, epoch, "use", bundle_id, applicability, invalidated_reason, updated_at)
SELECT q.body, q.epoch, 'experimental_match', q.bundle_id, 'current', NULL, q.updated_at
FROM model_bundle_current q
JOIN model_effective_bundles e ON e.body = q.body AND e.epoch = q.epoch AND e."use" = q."use"
WHERE q."use" = 'qualified_match' AND e.applicability = 'current'
  AND EXISTS (
      SELECT 1 FROM model_bundle_sim_current s LEFT JOIN model_reports r ON r.id = s.report_id
      WHERE s.bundle_id = q.bundle_id AND s."use" = 'qualified_match'
        AND (r.id IS NULL OR r.rule_revision <> 'controls-matching/2-unaided'))
  AND NOT EXISTS (
      SELECT 1 FROM model_bundle_current x
      WHERE x.body = q.body AND x.epoch = q.epoch AND x."use" = 'experimental_match')
  AND NOT EXISTS (
      SELECT 1 FROM model_bundle_revision_realizations binding
      JOIN model_realization_revisions r ON r.id = binding.realization_id
      WHERE binding.bundle_id = q.bundle_id AND (
          r.status <> 'candidate' OR r.numerical <> 'passed' OR r.release_gates <> 'passed'
          OR NOT EXISTS (
              SELECT 1 FROM model_effective_bundle_sims s
              WHERE s.bundle_id = q.bundle_id AND s."use" = 'qualified_match' AND s.realization_id = r.id)
          OR NOT EXISTS (
              SELECT 1 FROM model_target_eligibility_current c
              JOIN model_target_eligibility_snapshots v ON v.id = c.snapshot_id
              WHERE c.target = r.family || '@' || r.target_version AND v.status = 'eligible')
          OR NOT EXISTS (
              SELECT 1 FROM look_versions v JOIN version_manifests m ON m.look_version_id = v.id
              WHERE v.look = r.family AND v.version = r.target_version
                AND v.status IN ('provisional', 'rooted', 'published'))
          OR EXISTS (
              SELECT 1 FROM model_revoked_dependencies d
              WHERE d.kind = 'family_version' AND d.target = r.family || '@' || r.target_version)
          OR EXISTS (
              SELECT 1 FROM model_family_heads h
              WHERE h.family = r.family AND h.head_version = r.target_version AND h.applicability = 'invalidated')));

DROP VIEW model_effective_projections;
CREATE VIEW model_effective_projections AS
SELECT p.subject_key, p."use", p.capability, p.scope_key, p.selected_report_id,
       p.selected_candidate_kind, p.selected_candidate_id, p.selected_candidate_target,
       p.selected_candidate_version, p.pending_generation, p.updated_at,
       CASE WHEN superseded.id IS NOT NULL OR legacy.id IS NOT NULL THEN 'invalidated'
            ELSE p.applicability END AS applicability,
       CASE WHEN superseded.id IS NOT NULL THEN 'superseded'
            WHEN legacy.id IS NOT NULL THEN 'rule_reinterpretation'
            ELSE p.invalidated_reason END AS invalidated_reason
FROM model_current_projections p
LEFT JOIN model_superseded_realization_estimators superseded
    ON superseded.id = p.selected_candidate_id AND p.applicability = 'current'
LEFT JOIN model_reports legacy
    ON legacy.id = p.selected_report_id AND p.applicability = 'current'
       AND p."use" = 'qualified_match' AND p.capability = 'controls_matching'
       AND legacy.rule_revision <> 'controls-matching/2-unaided';

-- Old per-sim selections can survive replacement of a bundle head. They must
-- not restore a legacy controls report when choosing a current destination.
DROP VIEW model_effective_bundle_sims;
CREATE VIEW model_effective_bundle_sims AS
SELECT s.subject_key, s."use", s.bundle_id, s.realization_id, s.report_id, s.selection_generation,
       b.body, b.epoch
FROM model_bundle_sim_current s
JOIN model_bundle_revisions b ON b.id = s.bundle_id
WHERE (s."use" <> 'qualified_match' OR EXISTS (
    SELECT 1 FROM model_reports r WHERE r.id = s.report_id
      AND r.capability = 'controls_matching' AND r.outcome = 'pass'
      AND r.rule_revision = 'controls-matching/2-unaided'))
  AND NOT EXISTS (
    SELECT 1 FROM model_effective_bundles e
    WHERE e.body = b.body AND e.epoch = b.epoch AND e."use" = s."use"
      AND e.bundle_id = s.bundle_id AND e.applicability <> 'current')
  AND NOT EXISTS (
    SELECT 1 FROM model_dependency_generations g
    WHERE g.kind = 'bundle_revision' AND g.target = s.bundle_id AND g.generation > 0)
  AND NOT EXISTS (
    SELECT 1 FROM model_bundle_revision_realizations binding
    WHERE binding.bundle_id = s.bundle_id AND (
        EXISTS (SELECT 1 FROM model_superseded_realization_estimators superseded
                WHERE superseded.id = binding.realization_id)
        OR EXISTS (SELECT 1 FROM model_dependency_generations g
                   WHERE g.kind = 'realization_revision' AND g.target = binding.realization_id
                     AND g.generation > 0)));

UPDATE model_bundle_current
SET applicability = 'invalidated', invalidated_reason = 'rule_reinterpretation'
WHERE "use" = 'qualified_match' AND applicability = 'current'
  AND EXISTS (
      SELECT 1 FROM model_bundle_sim_current s
      LEFT JOIN model_reports r ON r.id = s.report_id
      WHERE s.bundle_id = model_bundle_current.bundle_id AND s."use" = 'qualified_match'
        AND (r.id IS NULL OR r.rule_revision <> 'controls-matching/2-unaided'));

UPDATE publication SET generation = generation + 1
WHERE EXISTS (
    SELECT 1 FROM model_current_projections p JOIN model_reports r ON r.id = p.selected_report_id
    WHERE p."use" = 'qualified_match' AND p.capability = 'controls_matching'
      AND p.applicability = 'current' AND r.rule_revision <> 'controls-matching/2-unaided')
OR EXISTS (
    SELECT 1 FROM model_bundle_sim_current s LEFT JOIN model_reports r ON r.id = s.report_id
    WHERE s."use" = 'qualified_match' AND (r.id IS NULL OR r.rule_revision <> 'controls-matching/2-unaided'));
