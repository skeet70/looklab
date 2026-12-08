ALTER TABLE model_realization_revisions ADD COLUMN fit_sample_counts TEXT
    CHECK (fit_sample_counts IS NULL OR json_valid(fit_sample_counts));

CREATE TABLE model_realization_fit_contributions (
    revision_id TEXT NOT NULL REFERENCES model_realization_revisions(id) ON DELETE CASCADE,
    contribution_id TEXT NOT NULL REFERENCES contributions(id) ON DELETE CASCADE,
    PRIMARY KEY (revision_id, contribution_id)
);
CREATE INDEX model_realization_fit_contributions_by_contribution
    ON model_realization_fit_contributions(contribution_id);
