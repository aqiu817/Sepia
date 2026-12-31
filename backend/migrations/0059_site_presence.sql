-- Replica presence (backend/src/replication.rs): a replica reports the build
-- it runs and the configuration version it last applied on every request to
-- its primary, and records when its primary last answered and which build
-- that primary runs, so each side can show the other's state.
ALTER TABLE replica_pairings ADD COLUMN replica_version TEXT;
ALTER TABLE replica_pairings ADD COLUMN sync_version INTEGER;
ALTER TABLE site_replication ADD COLUMN last_contact_at TEXT;
ALTER TABLE site_replication ADD COLUMN primary_version TEXT;
