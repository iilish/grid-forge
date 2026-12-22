DROP INDEX IF EXISTS events_recent_idx;
DROP INDEX IF EXISTS events_device_idx;

ALTER TABLE events RENAME TO events_partitioned;
ALTER TABLE events_legacy RENAME TO events;
ALTER INDEX events_legacy_pkey RENAME TO events_pkey;
ALTER INDEX events_legacy_recent_idx RENAME TO events_recent_idx;

DROP TABLE events_partitioned CASCADE;
