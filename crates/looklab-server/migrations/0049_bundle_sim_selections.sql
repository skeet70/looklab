CREATE TABLE model_bundle_sim_current (
    subject_key TEXT NOT NULL REFERENCES model_subjects (key),
    "use" TEXT NOT NULL CHECK ("use" IN ('qualified_match', 'experimental_match')),
    bundle_id TEXT NOT NULL,
    realization_id TEXT NOT NULL,
    selection_generation INTEGER NOT NULL,
    report_id TEXT REFERENCES model_reports (id),
    PRIMARY KEY (subject_key, "use"),
    FOREIGN KEY (bundle_id, realization_id)
        REFERENCES model_bundle_revision_realizations (bundle_id, realization_id)
);

CREATE VIEW model_bundle_head_sims AS
SELECT p.body, p.epoch, p.bundle_id, p."use", r.subject_key, r.id AS realization_id,
       CASE WHEN p."use" = 'qualified_match' THEN (
           SELECT q.selected_report_id
           FROM model_effective_projections q
           WHERE q.subject_key = r.subject_key AND q.selected_candidate_id = r.id
             AND q."use" = 'qualified_match' AND q.capability = 'controls_matching'
             AND q.applicability = 'current' AND q.selected_report_id IS NOT NULL
           ORDER BY q.updated_at DESC, q.selected_report_id
           LIMIT 1
       ) END AS report_id
FROM model_effective_bundles p
JOIN model_bundle_revision_realizations b ON b.bundle_id = p.bundle_id
JOIN model_realization_revisions r ON r.id = b.realization_id
WHERE p.applicability = 'current';

INSERT INTO model_bundle_sim_current (subject_key, "use", bundle_id, realization_id, report_id, selection_generation)
SELECT subject_key, "use", bundle_id, realization_id, report_id, 0
FROM model_bundle_head_sims;

CREATE TRIGGER model_bundle_sim_current_on_insert AFTER INSERT ON model_bundle_current
WHEN NEW.applicability = 'current'
BEGIN
    INSERT INTO model_bundle_sim_current (subject_key, "use", bundle_id, realization_id, report_id, selection_generation)
    SELECT subject_key, "use", bundle_id, realization_id, report_id, (SELECT generation + 1 FROM publication)
    FROM model_bundle_head_sims WHERE body = NEW.body AND epoch = NEW.epoch AND "use" = NEW."use"
    ON CONFLICT (subject_key, "use") DO UPDATE SET bundle_id = excluded.bundle_id,
        realization_id = excluded.realization_id, report_id = excluded.report_id,
        selection_generation = excluded.selection_generation;
END;

CREATE TRIGGER model_bundle_sim_current_on_update AFTER UPDATE ON model_bundle_current
WHEN NEW.applicability = 'current'
BEGIN
    INSERT INTO model_bundle_sim_current (subject_key, "use", bundle_id, realization_id, report_id, selection_generation)
    SELECT subject_key, "use", bundle_id, realization_id, report_id, (SELECT generation + 1 FROM publication)
    FROM model_bundle_head_sims WHERE body = NEW.body AND epoch = NEW.epoch AND "use" = NEW."use"
    ON CONFLICT (subject_key, "use") DO UPDATE SET bundle_id = excluded.bundle_id,
        realization_id = excluded.realization_id, report_id = excluded.report_id,
        selection_generation = excluded.selection_generation;
END;

CREATE VIEW model_effective_bundle_sims AS
SELECT s.subject_key, s."use", s.bundle_id, s.realization_id, s.report_id, s.selection_generation,
       b.body, b.epoch
FROM model_bundle_sim_current s
JOIN model_bundle_revisions b ON b.id = s.bundle_id
WHERE NOT EXISTS (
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
