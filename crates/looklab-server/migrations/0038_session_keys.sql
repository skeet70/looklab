-- SPDX-License-Identifier: AGPL-3.0-or-later
--
-- Browser sessions carry a certified session key (docs/03 §1, docs/05 §2).
-- Every row that predates this migration was handed out as a status link or a
-- pre-cutover browser session; none of them carries a session public key, so
-- all of them are revoked here and cannot authorize anything afterwards.

ALTER TABLE status_tokens RENAME TO sessions;
DROP INDEX IF EXISTS status_tokens_active_credential;

ALTER TABLE sessions ADD COLUMN expires_at INTEGER NOT NULL DEFAULT 0;
ALTER TABLE sessions ADD COLUMN last_used_at INTEGER;
ALTER TABLE sessions ADD COLUMN session_public_key BLOB;

UPDATE sessions
SET revoked_at = CAST(strftime('%s', 'now') AS INTEGER)
WHERE revoked_at IS NULL;

CREATE INDEX sessions_active_credential
    ON sessions (credential_id) WHERE revoked_at IS NULL;

ALTER TABLE send_manifests RENAME COLUMN assertion_hash TO token_hash;
ALTER TABLE contributions RENAME COLUMN signature TO session_token_hash;
ALTER TABLE manual_confirmations RENAME COLUMN assertion_hash TO session_token_hash;

-- Every send row belongs to a page that this cutover forces to reload.
DELETE FROM send_manifest_attestations;
DELETE FROM send_manifest_batches;
DELETE FROM send_manifests;
DELETE FROM nonces;
