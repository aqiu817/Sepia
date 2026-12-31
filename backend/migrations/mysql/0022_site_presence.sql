-- Replica presence; see the SQLite migration of the same name.
ALTER TABLE `replica_pairings` ADD COLUMN `replica_version` VARCHAR(64) NULL;
ALTER TABLE `replica_pairings` ADD COLUMN `sync_version` BIGINT NULL;
ALTER TABLE `site_replication` ADD COLUMN `last_contact_at` TEXT NULL;
ALTER TABLE `site_replication` ADD COLUMN `primary_version` VARCHAR(64) NULL;
