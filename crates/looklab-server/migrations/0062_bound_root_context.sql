CREATE TABLE root_inventory_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    method TEXT NOT NULL CHECK (method IN ('family-root/1', 'family-root/2-bound-context')),
    revision INTEGER NOT NULL CHECK (revision >= 0),
    authorized_generation INTEGER,
    authorization_reason TEXT,
    activated_generation INTEGER
);
INSERT INTO root_inventory_state VALUES (1, 'family-root/1', 0, NULL, NULL, NULL);

CREATE TABLE root_context_requests (
    contribution_id TEXT NOT NULL REFERENCES contributions(id),
    scope TEXT NOT NULL,
    reason TEXT,
    PRIMARY KEY (contribution_id, scope)
);
CREATE TABLE root_context_proposals (
    contribution_id TEXT NOT NULL REFERENCES contributions(id),
    scope TEXT NOT NULL,
    actor TEXT NOT NULL REFERENCES credentials(id),
    reason TEXT NOT NULL,
    proposed_at INTEGER NOT NULL,
    PRIMARY KEY (contribution_id, scope)
);
CREATE TABLE root_context_bindings (
    digest TEXT PRIMARY KEY NOT NULL,
    contribution_id TEXT NOT NULL REFERENCES contributions(id),
    scope TEXT NOT NULL,
    inventory_revision INTEGER NOT NULL,
    payload TEXT NOT NULL CHECK (json_valid(payload)),
    UNIQUE (digest, contribution_id, scope)
);
CREATE INDEX root_context_bindings_by_request ON root_context_bindings(contribution_id, scope);
CREATE TRIGGER root_context_bindings_no_update BEFORE UPDATE ON root_context_bindings
BEGIN SELECT RAISE(ABORT, 'root context is immutable'); END;
CREATE TABLE root_context_admission_links (
    root_id TEXT PRIMARY KEY NOT NULL REFERENCES root_admissions(id),
    digest TEXT NOT NULL UNIQUE REFERENCES root_context_bindings(digest) ON DELETE CASCADE,
    family TEXT NOT NULL
);
CREATE TABLE root_context_decisions (
    decision_key TEXT NOT NULL,
    contribution_id TEXT NOT NULL REFERENCES contributions(id),
    payload TEXT NOT NULL CHECK (json_valid(payload)),
    PRIMARY KEY (decision_key, contribution_id)
);
CREATE TABLE root_family_gate_cache (
    family TEXT PRIMARY KEY NOT NULL,
    commitment TEXT NOT NULL
);
CREATE TRIGGER root_inventory_insert AFTER INSERT ON root_admissions
BEGIN UPDATE root_inventory_state SET revision = revision + 1 WHERE id = 1; END;
CREATE TRIGGER root_inventory_revoke AFTER UPDATE OF revoked_at ON root_admissions
WHEN OLD.revoked_at IS NOT NEW.revoked_at
BEGIN UPDATE root_inventory_state SET revision = revision + 1 WHERE id = 1; END;
CREATE TRIGGER root_inventory_status AFTER UPDATE OF status ON contributions
WHEN OLD.status IS NOT NEW.status AND EXISTS (SELECT 1 FROM root_admissions WHERE contribution_id = NEW.id AND revoked_at IS NULL)
BEGIN UPDATE root_inventory_state SET revision = revision + 1 WHERE id = 1; END;
CREATE TRIGGER root_inventory_image_status AFTER UPDATE OF status, samples_hash, duplicate_of ON contribution_images
WHEN (OLD.status IS NOT NEW.status OR OLD.samples_hash IS NOT NEW.samples_hash OR OLD.duplicate_of IS NOT NEW.duplicate_of)
 AND EXISTS (SELECT 1 FROM root_admissions WHERE contribution_id=NEW.contribution_id AND revoked_at IS NULL)
BEGIN UPDATE root_inventory_state SET revision=revision+1 WHERE id=1; END;
CREATE TRIGGER root_inventory_dependency_change AFTER UPDATE OF generation ON model_dependency_generations
WHEN OLD.generation IS NOT NEW.generation AND EXISTS (
    SELECT 1 FROM root_context_admission_links l JOIN root_admissions a ON a.id=l.root_id
    JOIN root_context_bindings b ON b.digest=l.digest, json_each(b.payload,'$.dependencies') d
    WHERE a.revoked_at IS NULL AND json_extract(d.value,'$.dependency.kind')=NEW.kind
        AND json_extract(d.value,'$.dependency.target')=NEW.target
)
BEGIN UPDATE root_inventory_state SET revision=revision+1 WHERE id=1; END;
CREATE TRIGGER root_inventory_credential_status AFTER UPDATE OF tier, status ON credentials
WHEN (OLD.tier IS NOT NEW.tier OR OLD.status IS NOT NEW.status) AND EXISTS (
    SELECT 1 FROM root_admissions a JOIN contributions c ON c.id=a.contribution_id
    WHERE c.credential_id=NEW.id AND a.revoked_at IS NULL
)
BEGIN UPDATE root_inventory_state SET revision=revision+1 WHERE id=1; END;
CREATE TRIGGER root_inventory_credential_excluded AFTER INSERT ON credential_evidence_exclusions
WHEN EXISTS (
    SELECT 1 FROM root_admissions a JOIN contributions c ON c.id=a.contribution_id
    WHERE c.credential_id=NEW.credential_id AND a.revoked_at IS NULL
)
BEGIN UPDATE root_inventory_state SET revision=revision+1 WHERE id=1; END;
CREATE TRIGGER root_inventory_credential_restored AFTER DELETE ON credential_evidence_exclusions
WHEN EXISTS (
    SELECT 1 FROM root_admissions a JOIN contributions c ON c.id=a.contribution_id
    WHERE c.credential_id=OLD.credential_id AND a.revoked_at IS NULL
)
BEGIN UPDATE root_inventory_state SET revision=revision+1 WHERE id=1; END;
