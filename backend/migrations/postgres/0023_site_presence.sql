-- Replica presence; see the SQLite migration of the same name.
ALTER TABLE replica_pairings ADD COLUMN replica_version TEXT;
ALTER TABLE replica_pairings ADD COLUMN sync_version BIGINT;
ALTER TABLE site_replication ADD COLUMN last_contact_at TEXT;
ALTER TABLE site_replication ADD COLUMN primary_version TEXT;
