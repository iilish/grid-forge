use chrono::{DateTime, Utc};
use gridforge_domain::{DeviceState, OrgScope};
use sqlx::FromRow;
use sqlx::PgPool;

use crate::error::StoreError;

#[derive(Debug, Clone, FromRow)]
pub struct DeviceStateRow {
    pub device_id: String,
    pub power: Option<f64>,
    pub state_of_charge: Option<f64>,
    pub voltage: Option<f64>,
    pub boot_count: i64,
    pub seq: i64,
    pub last_seen_ts: DateTime<Utc>,
}

pub async fn device_states(
    pool: &PgPool,
    org: OrgScope,
    limit: i64,
) -> Result<Vec<DeviceStateRow>, StoreError> {
    sqlx::query_as::<_, DeviceStateRow>(
        "SELECT device_id, power, state_of_charge, voltage, boot_count, seq, last_seen_ts \
         FROM device_state WHERE org_id = $1 \
         ORDER BY last_seen_ts DESC, device_id ASC LIMIT $2",
    )
    .bind(org.get())
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(StoreError::Query)
}

pub async fn upsert_device_state(
    pool: &PgPool,
    org: OrgScope,
    state: &DeviceState,
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO device_state \
         (org_id, device_id, power, state_of_charge, voltage, boot_count, seq, last_seen_ts, last_sent_seq) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
         ON CONFLICT (org_id, device_id) DO UPDATE SET \
         power = EXCLUDED.power, \
         state_of_charge = EXCLUDED.state_of_charge, \
         voltage = EXCLUDED.voltage, \
         boot_count = EXCLUDED.boot_count, \
         seq = EXCLUDED.seq, \
         last_seen_ts = EXCLUDED.last_seen_ts, \
         last_sent_seq = GREATEST(COALESCE(device_state.last_sent_seq, 0), COALESCE(EXCLUDED.last_sent_seq, 0))",
    )
    .bind(org.get())
    .bind(&state.device_id)
    .bind(state.power)
    .bind(state.state_of_charge)
    .bind(state.voltage)
    .bind(state.boot_count)
    .bind(state.seq)
    .bind(state.last_seen_ts)
        .bind(state.last_sent_seq)
    .execute(pool)
    .await
    .map_err(StoreError::Query)?;
    Ok(())
}

pub async fn device_staleness(
    pool: &PgPool,
    org: OrgScope,
    stale_after_seconds: i64,
) -> Result<(Option<f64>, i64), StoreError> {
    let (age, stale) = sqlx::query_as::<_, (Option<f64>, i64)>(
        "SELECT extract(epoch FROM now() - min(last_seen_ts))::double precision, \
         count(*) FILTER (WHERE now() - last_seen_ts > make_interval(secs => $2)) \
         FROM device_state WHERE org_id = $1",
    )
    .bind(org.get())
    .bind(stale_after_seconds)
    .fetch_one(pool)
    .await
    .map_err(StoreError::Query)?;
    Ok((age, stale))
}
