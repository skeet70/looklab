-- A recipe score is assessed with a prediction, or unassessed with a reason and none.

CREATE TABLE recipe_scores_new (
    id                       TEXT NOT NULL PRIMARY KEY,
    body_id                  TEXT NOT NULL,
    epoch                    INTEGER NOT NULL,
    base_sim                 TEXT NOT NULL,
    settings                 TEXT NOT NULL,
    target_look              TEXT NOT NULL,
    metric                   TEXT NOT NULL DEFAULT 'looklab-scoring-metric/legacy-pre-clip/1',
    status                   TEXT NOT NULL DEFAULT 'assessed'
                             CHECK (status IN ('assessed', 'unassessed')),
    status_reason            TEXT CHECK (status_reason IN ('no_fitted_control_response')),
    predicted_de             REAL,
    predicted_sigma          REAL,
    measured_de              REAL,
    measured_sigma           REAL,
    raw_gap                  REAL,
    signed_residual          TEXT,
    n_verifications          INTEGER NOT NULL,
    input_transform_version  INTEGER NOT NULL,
    control_response_version INTEGER NOT NULL,
    look_version             INTEGER NOT NULL,
    target_encoding          TEXT,
    target_clip              REAL,
    output_encoding          TEXT,
    realization_clip         REAL,
    source_realization       TEXT,
    source_body_state        INTEGER,
    source_report            TEXT,
    source_scope             TEXT,
    updated_at               INTEGER NOT NULL,
    CHECK ((status = 'assessed' AND status_reason IS NULL AND predicted_de IS NOT NULL)
        OR (status = 'unassessed' AND status_reason IS NOT NULL AND predicted_de IS NULL
            AND source_realization IS NULL)),
    UNIQUE (body_id, epoch, base_sim, settings, target_look, source_realization, source_body_state, source_report, source_scope, metric, target_encoding, target_clip, output_encoding, realization_clip)
);

INSERT INTO recipe_scores_new (
    id, body_id, epoch, base_sim, settings, target_look, metric, predicted_de,
    predicted_sigma, measured_de, measured_sigma, raw_gap, signed_residual,
    n_verifications, input_transform_version, control_response_version, look_version,
    target_encoding, target_clip, output_encoding, realization_clip,
    source_realization, source_body_state, source_report, source_scope, updated_at
)
SELECT id, body_id, epoch, base_sim, settings, target_look, metric, predicted_de,
       predicted_sigma, measured_de, measured_sigma, raw_gap, signed_residual,
       n_verifications, input_transform_version, control_response_version, look_version,
       target_encoding, target_clip, output_encoding, realization_clip,
       source_realization, source_body_state, source_report, source_scope, updated_at
FROM recipe_scores;

DROP TABLE recipe_scores;
ALTER TABLE recipe_scores_new RENAME TO recipe_scores;
CREATE INDEX recipe_scores_by_look_body ON recipe_scores (target_look, body_id);
