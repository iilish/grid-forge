ALTER TABLE device_state
    ADD COLUMN last_sent_seq bigint NULL CHECK (last_sent_seq >= 0);
