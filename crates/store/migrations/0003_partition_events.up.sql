CREATE TABLE events_partitioned (
    id             uuid        NOT NULL,
    org_id         uuid        NOT NULL,
    device_id      text        NOT NULL CHECK (device_id <> ''),
    boot_count     bigint      NOT NULL CHECK (boot_count >= 0),
    seq            bigint      NOT NULL CHECK (seq >= 0),
    schema_ver     integer     NOT NULL CHECK (schema_ver >= 1),
    device_ts      timestamptz NOT NULL,
    ingest_ts      timestamptz NOT NULL,
    persisted_ts   timestamptz NOT NULL DEFAULT now(),
    payload        bytea       NOT NULL,
    payload_bytes  integer     NOT NULL CHECK (payload_bytes >= 0),
    payload_type   text        NOT NULL CHECK (payload_type <> ''),
    CONSTRAINT events_payload_size_matches CHECK (payload_bytes = octet_length(payload)),
    PRIMARY KEY (ingest_ts, id)
) PARTITION BY RANGE (ingest_ts);

CREATE TABLE events_default PARTITION OF events_partitioned DEFAULT;

CREATE TABLE events_2026_12 PARTITION OF events_partitioned
    FOR VALUES FROM ('2026-12-01') TO ('2027-01-01');
CREATE TABLE events_2027_01 PARTITION OF events_partitioned
    FOR VALUES FROM ('2027-01-01') TO ('2027-02-01');
CREATE TABLE events_2027_02 PARTITION OF events_partitioned
    FOR VALUES FROM ('2027-02-01') TO ('2027-03-01');

INSERT INTO events_partitioned
SELECT id, org_id, device_id, boot_count, seq, schema_ver, device_ts,
       ingest_ts, persisted_ts, payload, payload_bytes, payload_type
FROM events;

ALTER TABLE events RENAME TO events_legacy;
ALTER INDEX events_pkey RENAME TO events_legacy_pkey;
ALTER INDEX events_recent_idx RENAME TO events_legacy_recent_idx;
ALTER TABLE events_partitioned RENAME TO events;

CREATE INDEX events_recent_idx ON events (org_id, ingest_ts DESC, id DESC);
CREATE INDEX events_device_idx ON events (org_id, device_id, device_ts DESC);
