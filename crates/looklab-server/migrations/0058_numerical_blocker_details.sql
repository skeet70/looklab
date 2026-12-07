ALTER TABLE model_numerical_blockers ADD COLUMN failure TEXT CHECK (failure IS NULL OR json_valid(failure));
ALTER TABLE model_numerical_blockers ADD COLUMN added_evidence TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(added_evidence));
