use gridforge_domain::{DeviceState, OrgScope};
use sqlx::PgPool;

use crate::error::StoreError;

pub async fn upsert_device_state(
    pool: &PgPool,
    org: OrgScope,
    state: &DeviceState,
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO device_state \
         (org_id, device_id, power, state_of_charge, voltage, boot_count, seq, last_seen_ts) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
         ON CONFLICT (org_id, device_id) DO UPDATE SET \
         power = EXCLUDED.power, \
         state_of_charge = EXCLUDED.state_of_charge, \
         voltage = EXCLUDED.voltage, \
         boot_count = EXCLUDED.boot_count, \
         seq = EXCLUDED.seq, \
         last_seen_ts = EXCLUDED.last_seen_ts",
    )
    .bind(org.get())
    .bind(&state.device_id)
    .bind(state.power)
    .bind(state.state_of_charge)
    .bind(state.voltage)
    .bind(state.boot_count)
    .bind(state.seq)
    .bind(state.last_seen_ts)
    .execute(pool)
    .await
    .map_err(StoreError::Query)?;
    Ok(())
}
