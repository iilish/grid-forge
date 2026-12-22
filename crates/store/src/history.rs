use chrono::{DateTime, Utc};
use gridforge_domain::OrgScope;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use crate::error::StoreError;

#[derive(Debug, Clone, FromRow)]
pub struct DeviceHistoryRow {
    pub id: Uuid,
    pub seq: i64,
    pub boot_count: i64,
    pub device_ts: DateTime<Utc>,
    pub ingest_ts: DateTime<Utc>,
    pub payload: Vec<u8>,
    pub payload_type: String,
}

pub async fn device_history(
    pool: &PgPool,
    org: OrgScope,
    device_id: &str,
    limit: i64,
) -> Result<Vec<DeviceHistoryRow>, StoreError> {
    sqlx::query_as::<_, DeviceHistoryRow>(
        "SELECT id, seq, boot_count, device_ts, ingest_ts, payload, payload_type \
         FROM events \
         WHERE org_id = $1 AND device_id = $2 AND ingest_ts >= now() - interval '24 hours' \
         ORDER BY device_ts DESC, seq DESC \
         LIMIT $3",
    )
    .bind(org.get())
    .bind(device_id)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(StoreError::Query)
}

pub async fn device_exists(
    pool: &PgPool,
    org: OrgScope,
    device_id: &str,
) -> Result<bool, StoreError> {
    let found = sqlx::query_scalar::<_, i64>(
        "SELECT 1::bigint FROM device_state WHERE org_id = $1 AND device_id = $2 LIMIT 1",
    )
    .bind(org.get())
    .bind(device_id)
    .fetch_optional(pool)
    .await
    .map_err(StoreError::Query)?;
    Ok(found.is_some())
}
