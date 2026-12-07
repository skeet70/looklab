CREATE TABLE experimental_proposals (
    proposal_id TEXT NOT NULL PRIMARY KEY REFERENCES proposals (id),
    body TEXT NOT NULL,
    epoch INTEGER,
    sim_key TEXT,
    synthetic_epoch INTEGER NOT NULL CHECK (synthetic_epoch IN (0, 1)),
    active INTEGER NOT NULL DEFAULT 0 CHECK (active IN (0, 1)),
    CHECK ((epoch IS NULL) = (sim_key IS NULL))
);
CREATE INDEX experimental_proposals_body ON experimental_proposals (body);

ALTER TABLE proposals ADD COLUMN corrected_payload TEXT;
ALTER TABLE unmapped_contributions ADD COLUMN waiting INTEGER NOT NULL DEFAULT 1 CHECK (waiting IN (0, 1));
CREATE INDEX unmapped_contributions_unchecked ON unmapped_contributions (checked_snapshot_version) WHERE waiting = 1;
