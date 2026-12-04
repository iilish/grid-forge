CREATE TABLE device_state (
    org_id uuid NOT NULL,
    device_id text NOT NULL,
    power double precision,
    state_of_charge double precision,
    voltage double precision,
    boot_count bigint NOT NULL CHECK (boot_count >= 0),
    seq bigint NOT NULL CHECK (seq >= 0),
    last_seen_ts timestamptz NOT NULL,
    PRIMARY KEY (org_id, device_id)
);
