# Partition maintenance runbook

## Alert

`future_partitions_count < 2` (gauge served by `/metrics`) means `gridforge maintenance partitions` has not run recently enough to keep the rolling horizon (current month + `GRIDFORGE_FUTURE_PARTITIONS`, default 3) ahead of the clock.

## Manual run

```bash
kubectl -n staging exec deploy/gridforge-staging -- gridforge maintenance partitions
```

The command reads `DATABASE_URL`, `GRIDFORGE_RETENTION_MONTHS` (default 12), `GRIDFORGE_FUTURE_PARTITIONS` (default 3), and `GRIDFORGE_LEGACY_GRACE_MONTHS` (default 1). It prints `created <name>`, `dropped <name>`, `purged <name>` lines and a summary line `created=N dropped=N purged=N future_partitions=N`.

## Triage

1. Inspect the CronJob: `kubectl -n staging get cronjob | grep maintenance` and its Jobs: `kubectl -n staging get jobs`.
2. Read the last Job log: `kubectl -n staging logs job/<name>`.
3. Confirm the metric: `curl -s http://localhost:8080/metrics | grep future_partitions_count` (after a port-forward).
4. Run maintenance manually and confirm the summary shows `future_partitions=3`.

## `events_default` contamination

If maintenance was down past the horizon, inserts still succeed via the `events_default` DEFAULT partition, but creating that month's partition later fails because the DEFAULT partition already holds rows for that range. Remediate in one transaction:

```sql
BEGIN;
ALTER TABLE events DETACH PARTITION events_default;
CREATE TABLE events_YYYY_MM PARTITION OF events FOR VALUES FROM ('YYYY-MM-01') TO ('YYYY-MM+1-01');
INSERT INTO events_YYYY_MM SELECT * FROM events_default WHERE ingest_ts >= 'YYYY-MM-01' AND ingest_ts < 'YYYY-MM+1-01';
DELETE FROM events_default WHERE ingest_ts >= 'YYYY-MM-01' AND ingest_ts < 'YYYY-MM+1-01';
ALTER TABLE events ATTACH PARTITION events_default DEFAULT;
COMMIT;
```

Then re-run `gridforge maintenance partitions`.

## Legacy tables

Detached partitions are renamed `events_legacy_YYYY_MM` and kept for `GRIDFORGE_LEGACY_GRACE_MONTHS` (default 1) before being dropped by a subsequent maintenance run. List them with:

```sql
SELECT relname FROM pg_class WHERE relkind = 'r' AND relname LIKE 'events_legacy_%';
```
